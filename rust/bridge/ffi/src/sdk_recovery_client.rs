//! Go application and storage adapters for the managed Returning update driver.
use super::*;
use crate::production::recovery::{limits, STATE_MAX};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};
use syntra_core::proto::RecoveryBatch;
use syntra_net::lanes::{UpdateApplication, UpdateStatus, UpdateStream};
use syntra_runtime::recovery::{
    persistence::{
        DurableRecord, ExpectedPosition, PersistenceError, PersistenceScope, RecoveryPersistence,
        MAX_CHECKPOINT_BYTES, MAX_SCOPE_BYTES,
    },
    wire_client::RecoveryClientError,
};

#[repr(C)]
pub struct syntra_sdk_recovery_config_t {
    principal_scope: syntra_view_t,
    stable_stream: syntra_view_t,
    selector: syntra_view_t,
}

#[repr(C)]
pub struct syntra_sdk_recovery_request_t {
    operation: u32,
    connection_generation: u64,
    generation: u64,
    expected_generation: u64,
    principal_scope: syntra_view_t,
    stable_stream: syntra_view_t,
    checkpoint: syntra_view_t,
    predecessor: syntra_view_t,
    data: syntra_view_t,
}

#[repr(C)]
pub struct syntra_sdk_recovery_output_t {
    generation: u64,
    checkpoint: *mut u8,
    checkpoint_capacity: usize,
    checkpoint_len: usize,
    state: *mut u8,
    state_capacity: usize,
    state_len: usize,
}

#[repr(C)]
#[derive(Default)]
pub struct syntra_sdk_recovery_status_t {
    state: u32,
    failure: u32,
    rpc_code: i32,
    generation: u64,
}

type Callback = unsafe extern "C" fn(
    usize,
    syntra_sdk_recovery_request_t,
    *mut syntra_sdk_recovery_output_t,
) -> i32;
type Release = unsafe extern "C" fn(usize);

const LOAD: u32 = 1;
const COMMIT: u32 = 2;
const RESTORE: u32 = 3;
const APPLY: u32 = 4;
const ABSENT: i32 = 1;
const UNAVAILABLE: i32 = 2;
const CORRUPT: i32 = 3;
const CONFLICT: i32 = 4;
const COMMIT_UNKNOWN: i32 = 5;
const OVER_LIMIT: i32 = 6;

pub(super) struct RecoverySetup {
    scope: PersistenceScope,
    selector: Vec<u8>,
    bridge: Arc<Bridge>,
    joiner: Option<mpsc::Receiver<()>>,
}

impl RecoverySetup {
    pub(super) fn owner(&self) -> Arc<Bridge> {
        self.bridge.clone()
    }

    pub(super) fn joiner(&mut self) -> Option<mpsc::Receiver<()>> {
        self.joiner.take()
    }

    pub(super) fn open(self, path: TcpPath, trust: ClientTrust) -> Result<LaneClient, LaneError> {
        let stream = UpdateStream {
            principal_scope: self.scope.principal_scope().to_vec(),
            stable_stream: self.scope.stable_stream().to_vec(),
            selector: self.selector,
            store: Arc::new(Mutex::new(Store(self.bridge.clone()))),
            limits: limits(),
        };
        let app = Arc::new(Application(self.bridge));
        let inputs = move || Ok(trust.inputs());
        let cfg = CONFIG.clone();
        match path {
            TcpPath::Direct(address) => {
                LaneClient::tcp_with_updates_zeroizing(address, cfg, inputs, stream, app)
            }
            TcpPath::Routes(routes) => {
                LaneClient::tcp_routes_with_updates_zeroizing(routes, cfg, inputs, stream, app)
            }
        }
    }
}

pub(super) struct Bridge {
    cookie: usize,
    callback: Callback,
    release: Release,
    adopted: AtomicBool,
    released: mpsc::Sender<()>,
    // A prior generation's cancelled future can leave a running callback.
    serial: Mutex<()>,
    app_job: Arc<Semaphore>,
}

impl Bridge {
    pub(super) fn adopt(&self) {
        self.adopted.store(true, Ordering::Release);
    }

    fn invoke(&self, request: syntra_sdk_recovery_request_t) -> Result<Option<DurableRecord>, i32> {
        let _serial = self.serial.lock().map_err(|_| UNAVAILABLE)?;
        let op = request.operation;
        let mut checkpoint = vec![0; if op == LOAD { MAX_CHECKPOINT_BYTES } else { 0 }];
        let mut state = vec![
            0;
            if matches!(op, LOAD | APPLY) {
                STATE_MAX
            } else {
                0
            }
        ];
        let mut output = syntra_sdk_recovery_output_t {
            generation: 0,
            checkpoint: if checkpoint.is_empty() {
                std::ptr::null_mut()
            } else {
                checkpoint.as_mut_ptr()
            },
            checkpoint_capacity: checkpoint.len(),
            checkpoint_len: 0,
            state: if state.is_empty() {
                std::ptr::null_mut()
            } else {
                state.as_mut_ptr()
            },
            state_capacity: state.len(),
            state_len: 0,
        };
        // SAFETY: callback and cookie live through every bridge reference;
        // all borrowed views and writable buffers are disjoint and call-scoped.
        match unsafe { (self.callback)(self.cookie, request, &mut output) } {
            OK => (),
            ABSENT if op == LOAD => return Ok(None),
            rc => return Err(rc),
        }
        if output.checkpoint_len > checkpoint.len() || output.state_len > state.len() {
            return Err(if op == COMMIT {
                COMMIT_UNKNOWN
            } else {
                OVER_LIMIT
            });
        }
        if op == LOAD && (output.generation == 0 || output.checkpoint_len == 0) {
            return Err(CORRUPT);
        }
        checkpoint.truncate(output.checkpoint_len);
        state.truncate(output.state_len);
        Ok(Some(DurableRecord {
            generation: output.generation,
            checkpoint,
            application_state: state,
        }))
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        if self.adopted.load(Ordering::Acquire) {
            // SAFETY: no bridge reference or callback job remains.
            unsafe { (self.release)(self.cookie) };
            let _ = self.released.send(());
        }
    }
}

fn view(b: &[u8]) -> syntra_view_t {
    syntra_view_t {
        data: if b.is_empty() {
            std::ptr::null()
        } else {
            b.as_ptr()
        },
        len: b.len(),
    }
}

fn request(operation: u32) -> syntra_sdk_recovery_request_t {
    syntra_sdk_recovery_request_t {
        operation,
        connection_generation: 0,
        generation: 0,
        expected_generation: 0,
        principal_scope: view(&[]),
        stable_stream: view(&[]),
        checkpoint: view(&[]),
        predecessor: view(&[]),
        data: view(&[]),
    }
}

fn persistence_error(code: i32, commit: bool) -> PersistenceError {
    match code {
        UNAVAILABLE => PersistenceError::Unavailable,
        CORRUPT => PersistenceError::Corrupt,
        CONFLICT => PersistenceError::Conflict,
        OVER_LIMIT => PersistenceError::OverLimit,
        _ if commit => PersistenceError::CommitUnknown,
        _ => PersistenceError::Unavailable,
    }
}

struct Store(Arc<Bridge>);
impl RecoveryPersistence for Store {
    fn load(&self, scope: &PersistenceScope) -> Result<Option<DurableRecord>, PersistenceError> {
        self.0
            .invoke(syntra_sdk_recovery_request_t {
                principal_scope: view(scope.principal_scope()),
                stable_stream: view(scope.stable_stream()),
                ..request(LOAD)
            })
            .map_err(|e| persistence_error(e, false))
    }

    fn commit(
        &mut self,
        scope: &PersistenceScope,
        expected: Option<&ExpectedPosition>,
        record: DurableRecord,
    ) -> Result<(), PersistenceError> {
        if record.application_state.len() > STATE_MAX
            || record.checkpoint.len() > MAX_CHECKPOINT_BYTES
        {
            return Err(PersistenceError::OverLimit);
        }
        self.0
            .invoke(syntra_sdk_recovery_request_t {
                principal_scope: view(scope.principal_scope()),
                stable_stream: view(scope.stable_stream()),
                generation: record.generation,
                checkpoint: view(&record.checkpoint),
                data: view(&record.application_state),
                expected_generation: expected.map_or(0, |e| e.generation),
                predecessor: view(expected.map_or(&[], |e| e.checkpoint.as_slice())),
                ..request(COMMIT)
            })
            .map(|_| ())
            .map_err(|e| persistence_error(e, true))
    }
}

type Work<'a, T> = Pin<Box<dyn Future<Output = Result<T, RecoveryClientError>> + Send + 'a>>;
struct Application(Arc<Bridge>);

impl Application {
    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Bridge) -> Result<T, i32> + Send + 'static,
    ) -> Result<T, RecoveryClientError> {
        let bridge = self.0.clone();
        let permit = bridge
            .app_job
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| RecoveryClientError::WorkerStopped)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f(&bridge)
        })
        .await
        .map_err(|_| RecoveryClientError::WorkerStopped)?
        .map_err(|e| {
            if e == OVER_LIMIT {
                RecoveryClientError::ResourceExhausted
            } else {
                RecoveryClientError::Rpc(syntra_core::ErrorCode::Internal)
            }
        })
    }
}

impl UpdateApplication for Application {
    fn restore(&self, generation: u64, record: DurableRecord) -> Work<'_, ()> {
        Box::pin(self.run(move |b| {
            b.invoke(syntra_sdk_recovery_request_t {
                connection_generation: generation,
                generation: record.generation,
                checkpoint: view(&record.checkpoint),
                data: view(&record.application_state),
                ..request(RESTORE)
            })
            .map(|_| ())
        }))
    }

    fn apply(&self, generation: u64, batch: RecoveryBatch) -> Work<'_, Vec<u8>> {
        Box::pin(self.run(move |b| {
            b.invoke(syntra_sdk_recovery_request_t {
                connection_generation: generation,
                generation: batch.generation,
                checkpoint: view(&batch.result_checkpoint),
                predecessor: view(&batch.predecessor_checkpoint),
                data: view(&batch.batch_payload),
                ..request(APPLY)
            })
            .and_then(|record| record.map(|r| r.application_state).ok_or(UNAVAILABLE))
        }))
    }
}

/// # Safety
/// Configs are valid, aligned and readable for the call; `id` is exclusive and
/// disjoint. See the C header for retained callback and cookie obligations.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_open_recovery(
    config: *const syntra_managed_config_t,
    recovery: *const syntra_sdk_recovery_config_t,
    cookie: usize,
    work: Option<Callback>,
    drop_owner: Option<Release>,
    id: *mut u64,
) -> i32 {
    // SAFETY: configuration views are borrowed only during open_tcp.
    unsafe {
        open_tcp(
            config,
            TcpTarget::Direct,
            id,
            Some(Mode::Returning),
            Hello::Provided,
            || prepare(recovery, cookie, work, drop_owner),
        )
    }
}

/// The routed Returning client uses the same callback adoption and join rules.
///
/// # Safety
/// Both route arrays and config views remain live for the call; `id` is exclusive.
/// See the C header for the retained callback and cookie obligations.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_open_tcp_routes_recovery(
    config: *const syntra_managed_config_t,
    policy: *const routes::syntra_tcp_route_policy_t,
    recovery: *const syntra_sdk_recovery_config_t,
    cookie: usize,
    work: Option<Callback>,
    drop_owner: Option<Release>,
    id: *mut u64,
) -> i32 {
    // SAFETY: views are copied during open, and only the recovery cookie may be retained.
    unsafe {
        open_tcp(
            config,
            TcpTarget::Routes(policy),
            id,
            Some(Mode::Returning),
            Hello::Provided,
            || prepare(recovery, cookie, work, drop_owner),
        )
    }
}

/// Start Returning TCP with an empty hello and required recovery.
///
/// # Safety
/// Configs and optional policy and its counted arrays/views are borrowed for the
/// call. `id` is independently writable. The callback ownership and join rules
/// are identical to `syntra_sdk_open_recovery`.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_open_tcp_recovery_empty_hello(
    config: *const syntra_managed_config_t,
    policy: *const routes::syntra_tcp_route_policy_t,
    recovery: *const syntra_sdk_recovery_config_t,
    cookie: usize,
    work: Option<Callback>,
    drop_owner: Option<Release>,
    id: *mut u64,
) -> i32 {
    unsafe {
        open_tcp(
            config,
            TcpTarget::optional_policy(policy),
            id,
            Some(Mode::Returning),
            Hello::Empty,
            || prepare(recovery, cookie, work, drop_owner),
        )
    }
}

unsafe fn prepare(
    recovery: *const syntra_sdk_recovery_config_t,
    cookie: usize,
    work: Option<Callback>,
    drop_owner: Option<Release>,
) -> AbiResult<Option<RecoverySetup>> {
    // SAFETY: all configuration views are borrowed only during the open call.
    let r = unsafe { recovery.as_ref() }.ok_or(INVALID)?;
    let selector = unsafe { r.selector.copy(MAX_SCOPE_BYTES)? };
    if selector.is_empty() || cookie == 0 {
        return Err(INVALID);
    }
    let scope = PersistenceScope::new(
        unsafe { r.principal_scope.copy(MAX_SCOPE_BYTES)? },
        unsafe { r.stable_stream.copy(MAX_SCOPE_BYTES)? },
    )
    .map_err(|_| INVALID)?;
    let (released, joiner) = mpsc::channel();
    Ok(Some(RecoverySetup {
        scope,
        selector,
        joiner: Some(joiner),
        bridge: Arc::new(Bridge {
            cookie,
            callback: work.ok_or(INVALID)?,
            release: drop_owner.ok_or(INVALID)?,
            adopted: AtomicBool::new(false),
            released,
            serial: Mutex::new(()),
            app_job: Arc::new(Semaphore::new(1)),
        }),
    }))
}

fn status(value: UpdateStatus) -> syntra_sdk_recovery_status_t {
    use RecoveryClientError::*;
    let (state, generation, failure, rpc_code) = match value {
        UpdateStatus::Disabled => (0, 0, 0, 0),
        UpdateStatus::Waiting => (1, 0, 0, 0),
        UpdateStatus::Restoring(g) => (2, g, 0, 0),
        UpdateStatus::Restored(g) => (3, g, 0, 0),
        UpdateStatus::Failed(g, e) => (
            4,
            g,
            match e {
                CommitUnknown | Persistence(PersistenceError::CommitUnknown) => 1,
                Persistence(PersistenceError::Unavailable) => 2,
                Persistence(PersistenceError::Corrupt) => 3,
                Persistence(PersistenceError::Conflict) => 4,
                Persistence(PersistenceError::OverLimit) | ResourceExhausted => 5,
                StaleGeneration | RecoveryNeeded | ReconnectRequired => 6,
                _ => 7,
            },
            e.code().as_i32(),
        ),
    };
    syntra_sdk_recovery_status_t {
        state,
        failure,
        rpc_code,
        generation,
    }
}

/// # Safety
/// `out` is a valid, aligned, disjoint writable result.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_recovery_status(
    id: u64,
    out: *mut syntra_sdk_recovery_status_t,
) -> i32 {
    boundary(|| {
        // SAFETY: the caller supplies an exclusive output location.
        unsafe { write(out, Default::default())? };
        let owner = lookup(id)?;
        let s = owner.state.lock().map_err(|_| INTERNAL)?;
        let value = match s.live()? {
            Some(client) => client.update_status(),
            None if s.recovery_configured => UpdateStatus::Waiting,
            None => UpdateStatus::Disabled,
        };
        unsafe { out.write(status(value)) };
        Ok(OK)
    })
}
