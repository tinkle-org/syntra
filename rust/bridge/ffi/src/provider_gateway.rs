//! Trusted Go provider adapter. Policy jobs and foreign dispatch leases retain
//! the exact socket binding until the callback actually acknowledges stop.
use super::sdk_server::recovery_host::{Bridge as RecoveryBridge, Source as RecoveryAdapter};
use super::*;
use crate::production::{fresh, BUSY, CLOSED, EMPTY};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{OnceLock, Weak},
};
use syntra_core::secure_channel::{Carrier, Mode};
use syntra_net::{
    media::{Method as MediaMethod, SqliteMediaHost},
    RecoveryAuthenticatorFactory,
};
use syntra_net::{
    network::{
        GatewayAuthority, GatewayAuthorization, ManagedServer, TcpAttemptLimiter, TcpAttemptLimits,
        TcpFractionalAttemptLimits, TcpGatewayBinding, TcpGatewayConfig, TcpGatewayProvider,
        TcpModePolicy,
    },
    AuthenticatorFactory,
};
use syntra_runtime::recovery::wire::{RecoveryService, RecoverySource};
use syntra_runtime::{
    elapsed::{ElapsedClock, ElapsedDeadline},
    ExecutionBudget, ExecutionLease,
};
use syntra_runtime::{CancelToken, Handler};
use tokio::sync::{oneshot, Semaphore};
use zeroize::Zeroizing;

const MAX_ROUTES: usize = 256;
const MAX_METHOD_BYTES: usize = MAX_ROUTES * (512 + 1);
const MAX_PRINCIPAL: usize = 256;
const MAX_CONNECTIONS: u32 = 256;
const MAX_SHARED_CONNECTIONS: u32 = 4096;
const MAX_SHARED_EXECUTIONS: u32 = 1024;
const MAX_BUDGET_HANDLES: usize = 256;
const DEFAULT_CONNECTIONS_PER_IP: usize = 16;
const PERMIT_ON_ROUTE_MISS: u32 = 1 << 31;
// Internal callback stage, not a valid wire method.
const ROUTE_MISS: &str = "permit_route_miss";
pub(super) const MAX_POLICY: usize = 8;
pub(super) const LOOKUP: &str = "lookup";
pub(super) const AUTHORIZE: &str = "authorize";
pub(super) const MAX_AUTHORIZATION_GROUP: usize = 64;
#[path = "provider_terminal.rs"]
mod terminal;
pub(in crate::production) use terminal::ScopedBudget;
pub(super) use terminal::MAX_ACTIVE_POLICY;
#[path = "provider_media.rs"]
mod media;

#[repr(C)]
pub struct syntra_provider_gateway_config_t {
    address: syntra_view_t,
    scope: syntra_view_t,
    private_key: syntra_view_t,
    bootstrap_methods: syntra_view_t,
    returning_methods: syntra_view_t,
    server_key_id: u32,
    allow_empty_bootstrap: u32,
    allow_empty_returning: u32,
    terminal_methods: syntra_view_t,
    terminal_read_ms: u32,
    max_connections: u32,
    allow_wildcard_bind: u32,
    max_connections_per_ip: u32,
    max_request_budget_ms: u32,
    attempt_limits: TcpAttemptLimits,
}

#[repr(C)]
pub struct syntra_provider_gateway_budget_config_t {
    max_connections: u32,
    max_executions: u32,
    attempt_limits: TcpAttemptLimits,
    attempt_idle_ttl_ms: u32,
}

#[derive(Clone)]
struct SharedBudget {
    sockets: Arc<Semaphore>,
    execution: ExecutionBudget,
    execution_limit: usize,
    attempts: Option<Arc<TcpAttemptLimiter>>,
}

static BUDGETS: Mutex<BTreeMap<u64, SharedBudget>> = Mutex::new(BTreeMap::new());

/// # Safety
/// `config` is aligned, initialized and immutable for this call; `id` is
/// disjoint, aligned and exclusively writable. Neither pointer is retained.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_budget_open(
    config: *const syntra_provider_gateway_budget_config_t,
    id: *mut u64,
) -> i32 {
    // SAFETY: forwards the original config and output contract.
    unsafe { open_budget(config, None, id) }
}

/// Open a shared budget with explicit fixed-point rates. The legacy attempt
/// limits must be all zero; fractional limits and a positive idle TTL are required.
///
/// # Safety
/// Same pointer contract as [`syntra_sdk_provider_budget_open`]. `attempts` is
/// nonnull, aligned, initialized, immutable for this call and disjoint from `id`.
/// Neither input is retained.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_provider_budget_open_fractional(
    config: *const syntra_provider_gateway_budget_config_t,
    attempts: *const TcpFractionalAttemptLimits,
    id: *mut u64,
) -> i32 {
    // SAFETY: all input and output pointers follow the borrowed contract above.
    unsafe { open_budget(config, Some(attempts), id) }
}

// Both ABI entry points use the same validation and handle registry.
unsafe fn open_budget(
    config: *const syntra_provider_gateway_budget_config_t,
    fractional: Option<*const TcpFractionalAttemptLimits>,
    id: *mut u64,
) -> i32 {
    boundary(|| {
        // SAFETY: the caller provides these live, disjoint pointers.
        unsafe { write(id, 0)? };
        let config = unsafe { config.as_ref() }.ok_or(INVALID)?;
        if !(1..=MAX_SHARED_CONNECTIONS).contains(&config.max_connections)
            || !(1..=MAX_SHARED_EXECUTIONS).contains(&config.max_executions)
        {
            return Err(INVALID);
        }
        let legacy = config.attempt_limits;
        let ttl = Duration::from_millis(config.attempt_idle_ttl_ms.into());
        let attempts = match fractional {
            Some(input) => {
                if legacy != TcpAttemptLimits::default() {
                    return Err(INVALID);
                }
                // SAFETY: the caller supplies a live immutable record.
                let limits = unsafe { input.as_ref() }.ok_or(INVALID)?;
                Some(TcpAttemptLimiter::shared_fractional(*limits, ttl).map_err(|_| INVALID)?)
            }
            None if legacy == TcpAttemptLimits::default() && ttl.is_zero() => None,
            None => Some(TcpAttemptLimiter::shared(legacy, ttl).map_err(|_| INVALID)?),
        };
        let mut budgets = BUDGETS.lock().map_err(|_| INTERNAL)?;
        if budgets.len() >= MAX_BUDGET_HANDLES {
            return Err(BUSY);
        }
        let key = fresh()?;
        let execution_limit = config.max_executions as usize;
        budgets.insert(
            key,
            SharedBudget {
                sockets: Arc::new(Semaphore::new(config.max_connections as usize)),
                execution: ExecutionBudget::new(execution_limit),
                execution_limit,
                attempts,
            },
        );
        // SAFETY: checked above and still exclusively writable.
        unsafe { id.write(key) };
        Ok(OK)
    })
}

#[no_mangle]
pub extern "C" fn syntra_sdk_provider_budget_close(id: u64) -> i32 {
    boundary(|| {
        BUDGETS.lock().map_err(|_| INTERNAL)?.remove(&id);
        Ok(OK)
    })
}

#[repr(C)]
pub struct syntra_provider_gateway_options_t {
    budget: u64,
    max_rpcs_per_socket: u32,
    media_directory: syntra_view_t,
    media_grants: syntra_view_t,
}

/// # Safety
/// Same callback-transfer and writable-output contract as the original bind.
/// Config, options and their views are borrowed, immutable and live through
/// this call. The optional recovery callback borrows input only per invocation.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn syntra_sdk_provider_gateway_with_options(
    config: *const syntra_provider_gateway_config_t,
    options: *const syntra_provider_gateway_options_t,
    handlers: usize,
    start: Option<sdk_server::Start>,
    finish_cookie: Option<sdk_server::Release>,
    drop_owner: Option<sdk_server::Release>,
    work: Option<sdk_server::recovery_host::Callback>,
    id: *mut u64,
    port: *mut u16,
) -> i32 {
    // SAFETY: register validates outputs and callback transfer; borrowed views
    // are copied by the synchronous bind closure before the worker can start.
    unsafe {
        sdk_server::register(
            || {
                let options = options.as_ref().ok_or(INVALID)?;
                let media = if options.media_directory.len == 0 && options.media_grants.len == 0 {
                    None
                } else {
                    Some(media::Config::from_views(
                        options.media_directory,
                        options.media_grants,
                    )?)
                };
                let recovery = work
                    .map(|callback| RecoveryBridge::new(handlers, callback))
                    .transpose()?;
                Control::bind(
                    config,
                    recovery,
                    media,
                    options.budget,
                    options.max_rpcs_per_socket,
                )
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

#[repr(C)]
#[derive(Default)]
pub(super) struct syntra_provider_peer_t {
    ip: [u8; 16],
    handshake_hash: [u8; 32],
    verified: u32,
}

#[repr(C)]
#[derive(Default)]
pub struct syntra_provider_info_t {
    scope: syntra_bytes_t,
    principal: syntra_bytes_t,
    connection: u64,
    handle: u64,
    epoch: u64,
    server_key_id: u32,
    peer: syntra_provider_peer_t,
}

type PolicyResult = Result<Zeroizing<Vec<u8>>, AuthError>;
type PolicyFuture<T> = Pin<Box<dyn Future<Output = Result<T, AuthError>> + Send>>;

pub(super) struct Job {
    binding: Arc<Binding>,
    input: Option<(&'static str, Zeroizing<Vec<u8>>)>,
    reply: oneshot::Sender<PolicyResult>,
    deadline: ElapsedDeadline,
    terminal: bool,
    authorizing: bool,
    _lease: Option<ExecutionLease>,
}

impl Job {
    pub(super) fn cancelled(&self) -> bool {
        self.binding.stopped() || self.reply.is_closed() || self.deadline.check().is_err()
    }
}

#[derive(Default)]
pub(super) struct PolicyJobs {
    pub(super) jobs: BTreeMap<u64, Job>,
    closed: bool,
}

impl PolicyJobs {
    pub(super) fn budget(&self, token: u64) -> Option<Duration> {
        let job = self
            .jobs
            .get(&token)
            .filter(|j| j.input.is_none() && !j.cancelled())?;
        job.deadline.remaining().ok()
    }
    pub(super) fn reap(&mut self) {
        self.jobs.retain(|_, j| j.input.is_none() || !j.cancelled());
    }

    pub(super) fn take(&mut self) -> Option<(u64, &'static str, Zeroizing<Vec<u8>>)> {
        self.reap();
        if self.closed {
            return None;
        }
        self.jobs.iter_mut().find_map(|(&id, j)| {
            let (stage, credential) = j.input.take()?;
            Some((id, stage, credential))
        })
    }

    pub(super) unsafe fn complete(
        &mut self,
        token: u64,
        code: i32,
        result: syntra_view_t,
    ) -> AbiResult<i32> {
        if self.jobs.get(&token).is_none_or(|j| j.input.is_some()) {
            return Err(STALE);
        }
        let job = self.jobs.remove(&token).ok_or(STALE)?;
        if self.closed || job.cancelled() {
            return Ok(STALE);
        }
        // SAFETY: the foreign caller retains an immutable view for this call.
        // Invalid output also acknowledges the job and fails closed.
        let value = if code == OK {
            unsafe { result.copy(MAX_PRINCIPAL) }
                .map(Zeroizing::new)
                .ok()
        } else {
            None
        };
        let sent = job.reply.send(value.ok_or_else(AuthError::unauthenticated));
        Ok(if sent.is_ok() { OK } else { STALE })
    }
}

struct Registry {
    max_connections: usize,
    execution: Option<ExecutionBudget>,
    bindings: Mutex<BTreeMap<u64, Weak<Binding>>>,
    policy: Mutex<PolicyJobs>,
    dispatches: Weak<Mutex<Dispatches>>,
    bootstrap: Arc<Allowlist>,
    returning: Arc<Allowlist>,
    allow_empty_bootstrap: bool,
    allow_empty_returning: bool,
    permit_on_route_miss: bool,
    recovery: Option<Arc<RecoveryBridge>>,
    terminal: Option<terminal::Settings>,
    media: Option<Arc<SqliteMediaHost>>,
}

struct Factory(Arc<Registry>);
impl AuthenticatorFactory for Factory {
    fn create(&self, _: &VerifiedIdentity) -> Result<Arc<dyn Authenticator>, AuthError> {
        Err(AuthError::unauthenticated())
    }

    fn tcp_gateway_provider(&self) -> Option<&dyn TcpGatewayProvider> {
        Some(self)
    }

    fn execution_budget(&self) -> ExecutionBudget {
        let default_factory = |_: &VerifiedIdentity| -> Result<Arc<dyn Authenticator>, AuthError> {
            Err(AuthError::unauthenticated())
        };
        self.0
            .execution
            .clone()
            .unwrap_or_else(|| default_factory.execution_budget())
    }
}

impl TcpGatewayProvider for Factory {
    fn begin(
        &self,
        selector: &Context,
        connection: u64,
        peer_ip: IpAddr,
        stop: CancelToken,
        socket_closed: CancelToken,
    ) -> Result<Arc<dyn TcpGatewayBinding>, AuthError> {
        let registry = &self.0;
        let (methods, allow_empty) = match selector.mode {
            Mode::Bootstrap => (&registry.bootstrap, registry.allow_empty_bootstrap),
            Mode::Returning => (&registry.returning, registry.allow_empty_returning),
        };
        if methods.0.is_empty()
            && (selector.mode != Mode::Returning
                || (registry.recovery.is_none() && registry.media.is_none()))
        {
            return Err(AuthError::denied());
        }
        let mut bindings = registry.bindings.lock().map_err(|_| AuthError::denied())?;
        bindings.retain(|_, b| b.strong_count() != 0);
        if bindings.len() >= registry.max_connections
            || bindings.values().filter_map(Weak::upgrade).any(|b| {
                b.selector == *selector && (b.stopped() || b.closing.load(Ordering::Acquire))
            })
        {
            return Err(AuthError::denied());
        }
        let binding = Arc::new(Binding {
            selector: selector.clone(),
            connection,
            peer_ip,
            handshake_hash: OnceLock::new(),
            stop,
            closing: AtomicBool::new(false),
            terminal_host: OnceLock::new(),
            socket_closed,
            methods: methods.clone(),
            allow_empty,
            registry: Arc::downgrade(registry),
            principal: OnceLock::new(),
            authorization_scope: OnceLock::new(),
        });
        bindings.insert(connection, Arc::downgrade(&binding));
        Ok(binding)
    }
}

pub(crate) struct Binding {
    selector: Context,
    connection: u64,
    peer_ip: IpAddr,
    handshake_hash: OnceLock<[u8; 32]>,
    stop: CancelToken,
    closing: AtomicBool,
    terminal_host: OnceLock<Weak<syntra_runtime::Host>>,
    socket_closed: CancelToken,
    methods: Arc<Allowlist>,
    allow_empty: bool,
    registry: Weak<Registry>,
    principal: OnceLock<Principal>,
    // Unset while unclassified; None is completed authorization without a group.
    // Initializing this is serialized with group close by Registry::bindings.
    authorization_scope: OnceLock<Option<AuthorizationScope>>,
}

struct AuthorizationScope {
    group: Vec<u8>,
    epoch: u64,
}

impl Binding {
    pub(super) fn recovery_caller(&self) -> (&Context, u64, Option<&Principal>) {
        (&self.selector, self.connection, self.principal.get())
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stop.is_cancelled()
    }

    async fn policy(
        self: &Arc<Self>,
        stage: &'static str,
        input: Zeroizing<Vec<u8>>,
        deadline: ElapsedDeadline,
    ) -> PolicyResult {
        self.run_policy(stage, input, deadline, false, None).await
    }

    async fn run_policy(
        self: &Arc<Self>,
        stage: &'static str,
        input: Zeroizing<Vec<u8>>,
        deadline: ElapsedDeadline,
        terminal: bool,
        lease: Option<ExecutionLease>,
    ) -> PolicyResult {
        let registry = self
            .registry
            .upgrade()
            .ok_or_else(AuthError::unauthenticated)?;
        let rx = {
            let mut queue = registry.policy.lock().map_err(|_| AuthError::denied())?;
            queue.reap();
            let limit = if terminal {
                terminal::MAX_TERMINAL_POLICY
            } else {
                MAX_POLICY
            };
            if queue.closed
                || self.stopped()
                || deadline.check().is_err()
                || queue
                    .jobs
                    .values()
                    .filter(|j| j.terminal == terminal)
                    .count()
                    >= limit
            {
                return Err(AuthError::denied());
            }
            let (reply, rx) = oneshot::channel();
            let id = fresh().map_err(|_| AuthError::denied())?;
            queue.jobs.insert(
                id,
                Job {
                    binding: self.clone(),
                    input: Some((stage, input)),
                    reply,
                    deadline: deadline.clone(),
                    terminal,
                    authorizing: stage == AUTHORIZE,
                    _lease: lease,
                },
            );
            rx
        };
        let value = rx.await.map_err(|_| AuthError::unauthenticated())??;
        if self.stopped() || deadline.check().is_err() {
            return Err(AuthError::unauthenticated());
        }
        Ok(value)
    }

    pub(super) fn info(&self) -> AbiResult<syntra_provider_info_t> {
        let mut info = syntra_provider_info_t {
            connection: self.connection,
            handle: u64::from_be_bytes(self.selector.handle),
            epoch: self.selector.epoch,
            server_key_id: self.selector.server_key_id,
            peer: self.peer_info(),
            ..Default::default()
        };
        // SAFETY: distinct valid local output slots; the caller receives both
        // Rust allocations in a single already-validated output record.
        unsafe {
            buffer(
                self.selector.scope.clone(),
                &mut info.scope.data,
                &mut info.scope.len,
            )?;
            if let Some(principal) = self.principal.get() {
                buffer(
                    principal.subject.as_bytes().to_vec(),
                    &mut info.principal.data,
                    &mut info.principal.len,
                )?;
            }
        }
        Ok(info)
    }

    pub(super) fn peer_info(&self) -> syntra_provider_peer_t {
        let ip = match self.peer_ip {
            IpAddr::V4(ip) => ip.to_ipv6_mapped().octets(),
            IpAddr::V6(ip) => ip.octets(),
        };
        let hash = self.handshake_hash.get();
        syntra_provider_peer_t {
            ip,
            handshake_hash: hash.copied().unwrap_or_default(),
            verified: u32::from(hash.is_some()),
        }
    }
}

impl TcpGatewayBinding for Binding {
    fn terminal_installed(&self, host: &Arc<syntra_runtime::Host>) {
        let _ = self.terminal_host.set(Arc::downgrade(host));
    }

    fn recovery_source(self: Arc<Self>) -> Option<Arc<dyn RecoverySource>> {
        let bridge = self.registry.upgrade()?.recovery.clone()?;
        self.principal.get()?;
        (self.selector.mode == Mode::Returning)
            .then(|| Arc::new(RecoveryAdapter::new(bridge, self)) as Arc<dyn RecoverySource>)
    }

    fn lookup(self: Arc<Self>, budget: ElapsedDeadline) -> PolicyFuture<Secret32> {
        Box::pin(async move {
            let data = self.policy(LOOKUP, Zeroizing::default(), budget).await?;
            let key: &[u8; 32] = data
                .as_slice()
                .try_into()
                .map_err(|_| AuthError::unauthenticated())?;
            Ok(Secret32::from_borrowed(key))
        })
    }

    fn authorize(
        self: Arc<Self>,
        identity: &VerifiedIdentity,
        hello: Zeroizing<Vec<u8>>,
        budget: ElapsedDeadline,
    ) -> PolicyFuture<GatewayAuthorization> {
        let verified = identity.context() == &self.selector;
        let handshake_hash = *identity.handshake_hash();
        Box::pin(async move {
            if !verified || (hello.is_empty() && !self.allow_empty) {
                return Err(AuthError::unauthenticated());
            }
            self.handshake_hash
                .set(handshake_hash)
                .map_err(|_| AuthError::unauthenticated())?;
            let data = self.policy(AUTHORIZE, hello, budget.clone()).await?;
            let subject = std::str::from_utf8(&data)
                .ok()
                .filter(|s| !s.is_empty())
                .ok_or_else(AuthError::unauthenticated)?;
            let principal = Principal::new(subject);
            let registry = self.registry.upgrade().ok_or_else(AuthError::denied)?;
            {
                let _bindings = registry.bindings.lock().map_err(|_| AuthError::denied())?;
                if self.stopped() || budget.check().is_err() {
                    return Err(AuthError::unauthenticated());
                }
                self.principal
                    .set(principal.clone())
                    .map_err(|_| AuthError::unauthenticated())?;
                self.authorization_scope.get_or_init(|| None);
            }
            let dispatches = registry
                .dispatches
                .upgrade()
                .ok_or_else(AuthError::denied)?;
            let authority = match registry
                .terminal
                .as_ref()
                .filter(|_| self.selector.mode == Mode::Returning)
            {
                Some(config) if principal != Principal::anonymous() => {
                    GatewayAuthority::Terminal(config.policy(self.clone()), config.scoped.clone())
                }
                Some(_) => return Err(AuthError::unauthenticated()),
                None => GatewayAuthority::LocalRevocation(self.stop.clone()),
            };
            let ordinary = ForeignHandler {
                policy: self.clone(),
                dispatches,
            };
            let handler: Arc<dyn Handler> = match &registry.media {
                Some(host) if self.selector.mode == Mode::Returning => {
                    let binding = self.clone();
                    let media = host
                        .handler_fenced(principal.clone(), Arc::new(move || !binding.stopped()));
                    Arc::new(media::Routes { ordinary, media })
                }
                _ => Arc::new(ordinary),
            };
            Ok(GatewayAuthorization {
                principal,
                handler,
                authority,
            })
        })
    }
}

impl DispatchPolicy for Arc<Binding> {
    fn request_budget(&self, method: &str, payload: &[u8]) -> Option<Duration> {
        if self.selector.mode != Mode::Returning {
            return None;
        }
        self.registry
            .upgrade()?
            .terminal
            .as_ref()?
            .request_budget(method, payload)
    }

    fn scoped_budget(&self, method: &str, payload: &[u8]) -> Option<ScopedBudget> {
        if self.selector.mode != Mode::Returning {
            return None;
        }
        self.registry
            .upgrade()?
            .terminal
            .as_ref()?
            .scoped_budget(method, payload)
    }

    fn authorize(&self, principal: &Principal, method: &str) -> Result<(), AuthError> {
        if self.stopped() || self.principal.get() != Some(principal) {
            return Err(AuthError::unauthenticated());
        }
        self.methods
            .0
            .contains(method)
            .then_some(())
            .or_else(|| self.route_miss_stage(method).map(|_| ()))
            .ok_or_else(AuthError::denied)
    }
    fn route_miss_stage(&self, method: &str) -> Option<&'static str> {
        (self.registry.upgrade()?.permit_on_route_miss && !self.methods.0.contains(method))
            .then_some(ROUTE_MISS)
    }
    fn peer(
        &self,
        context: Option<&syntra_runtime::RequestContext>,
        method: &str,
    ) -> AbiResult<u64> {
        let principal = context.and_then(|c| c.bound_principal()).ok_or(CLOSED)?;
        self.authorize(&principal, method).map_err(|_| STALE)?;
        Ok(self.connection)
    }
    fn binding(&self) -> Option<Arc<Binding>> {
        Some(self.clone())
    }
    fn terminal_method(&self, path: &str) -> Option<crate::production::TerminalDispatch> {
        use crate::production::TerminalDispatch;
        if self.selector.mode != Mode::Returning {
            return None;
        }
        let registry = self.registry.upgrade()?;
        let policy = registry.terminal.as_ref()?;
        if policy.methods.contains_key(path) {
            return Some(TerminalDispatch::Direct);
        }
        policy
            .wrappers
            .get(path)
            .map(|&allow_ordinary| TerminalDispatch::Wrapper { allow_ordinary })
    }
}

struct Reject;
impl KeyStore for Reject {
    fn lookup(&self, _: &Context) -> Result<Secret32, Error> {
        Err(Error::Authentication)
    }
}

pub(super) struct Control {
    registry: Arc<Registry>,
    server: ManagedServer,
    pub(super) recovery: Option<Arc<RecoveryService>>,
    group_join: Arc<AtomicBool>,
}

pub(super) struct GroupJoin {
    gate: Arc<AtomicBool>,
    pub(super) sockets: SocketJoin,
}

#[derive(Default)]
pub(super) struct SocketJoin {
    native: Vec<CancelToken>,
    bindings: Vec<Weak<Binding>>,
    // One ID per connection, even if both tracking layers own it.
    pub(super) selected: HashSet<u64>,
}

impl SocketJoin {
    pub(super) fn done(&self) -> bool {
        self.native.iter().all(CancelToken::is_cancelled)
            && self.bindings.iter().all(|b| b.strong_count() == 0)
    }
}

impl Drop for GroupJoin {
    fn drop(&mut self) {
        self.gate.store(false, Ordering::Release);
    }
}

fn routes(bytes: Vec<u8>) -> AbiResult<Arc<Allowlist>> {
    let mut paths = HashSet::new();
    if !bytes.is_empty() {
        for path in std::str::from_utf8(&bytes)
            .map_err(|_| INVALID)?
            .split('\n')
        {
            syntra_core::validate_method(path).map_err(|_| INVALID)?;
            if paths.len() == MAX_ROUTES || !paths.insert(path.to_owned()) {
                return Err(INVALID);
            }
        }
    }
    Ok(Arc::new(Allowlist(paths)))
}

#[cfg(test)]
fn bind_address(bytes: &[u8], allow_wildcard: u32, maximum: u32) -> AbiResult<(SocketAddr, usize)> {
    bind_address_with_limit(bytes, allow_wildcard, maximum, MAX_CONNECTIONS)
}

fn bind_address_with_limit(
    bytes: &[u8],
    allow_wildcard: u32,
    maximum: u32,
    limit: u32,
) -> AbiResult<(SocketAddr, usize)> {
    let raw = std::str::from_utf8(bytes).map_err(|_| INVALID)?;
    if raw.contains('%') || allow_wildcard > 1 || maximum > limit {
        return Err(INVALID);
    }
    let address: SocketAddr = raw.parse().map_err(|_| INVALID)?;
    let ip = address.ip();
    if ip.to_canonical().is_multicast()
        || (ip.to_canonical().is_unspecified()
            && (!ip.is_unspecified() || allow_wildcard != 1 || maximum == 0))
    {
        return Err(INVALID);
    }
    Ok((
        address,
        if maximum == 0 {
            LIMIT
        } else {
            maximum as usize
        },
    ))
}

impl Control {
    pub(super) unsafe fn bind_fenced(
        c: *const syntra_provider_gateway_config_t,
    ) -> AbiResult<(syntra_listener_t, u16)> {
        // SAFETY: unchanged borrowed config contract.
        unsafe { Self::bind_with_recovery(c, None) }
    }

    pub(super) unsafe fn bind_with_recovery(
        c: *const syntra_provider_gateway_config_t,
        recovery: Option<Arc<RecoveryBridge>>,
    ) -> AbiResult<(syntra_listener_t, u16)> {
        // SAFETY: unchanged borrowed config contract.
        unsafe { Self::bind(c, recovery, None, 0, 0) }
    }

    unsafe fn bind(
        c: *const syntra_provider_gateway_config_t,
        recovery: Option<Arc<RecoveryBridge>>,
        media: Option<media::Config>,
        budget: u64,
        max_rpcs_per_socket: u32,
    ) -> AbiResult<(syntra_listener_t, u16)> {
        // SAFETY: forwards the same borrowed config for this bind only.
        unsafe {
            Self::bind_on_clock(
                c,
                recovery,
                media,
                budget,
                max_rpcs_per_socket,
                ElapsedClock::new(),
            )
        }
    }

    unsafe fn bind_on_clock(
        c: *const syntra_provider_gateway_config_t,
        recovery: Option<Arc<RecoveryBridge>>,
        media: Option<media::Config>,
        budget: u64,
        max_rpcs_per_socket: u32,
        clock: ElapsedClock,
    ) -> AbiResult<(syntra_listener_t, u16)> {
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(INVALID);
        }
        // SAFETY: immutable bounded config and views live through bind.
        let c = unsafe { c.as_ref() }.ok_or(INVALID)?;
        let permit_on_route_miss = max_rpcs_per_socket & PERMIT_ON_ROUTE_MISS != 0;
        let max_rpcs_per_socket = max_rpcs_per_socket & !PERMIT_ON_ROUTE_MISS;
        let shared = if budget == 0 {
            None
        } else {
            let budgets = BUDGETS.lock().map_err(|_| INTERNAL)?;
            Some(budgets.get(&budget).cloned().ok_or(INVALID)?)
        };
        let ((address, max_connections), scope, private_key, bootstrap, returning) = unsafe {
            (
                bind_address_with_limit(
                    &c.address.copy(64)?,
                    c.allow_wildcard_bind,
                    c.max_connections,
                    if shared.is_some() {
                        MAX_SHARED_CONNECTIONS
                    } else {
                        MAX_CONNECTIONS
                    },
                )?,
                c.scope.copy(255)?,
                c.private_key.nonzero_secret()?,
                routes(c.bootstrap_methods.copy(MAX_METHOD_BYTES)?)?,
                routes(c.returning_methods.copy(MAX_METHOD_BYTES)?)?,
            )
        };
        if scope.is_empty()
            || std::str::from_utf8(&scope).is_err()
            || bootstrap.0.len() + returning.0.len() > MAX_ROUTES
            || bootstrap.0.is_empty()
                && returning.0.is_empty()
                && recovery.is_none()
                && media.is_none()
            || c.allow_empty_bootstrap > 1
            || c.allow_empty_returning > 1
        {
            return Err(INVALID);
        }
        let per_ip = match c.max_connections_per_ip as usize {
            0 => max_connections.min(DEFAULT_CONNECTIONS_PER_IP),
            n if n <= max_connections => n,
            _ => return Err(INVALID),
        };
        let admission = if let Some(shared) = &shared {
            if c.attempt_limits != TcpAttemptLimits::default() {
                return Err(INVALID);
            }
            Admission::with_shared_tcp_limits(
                max_connections,
                per_ip,
                shared.attempts.clone(),
                shared.sockets.clone(),
            )
        } else {
            let attempts = if c.attempt_limits == TcpAttemptLimits::default() {
                None
            } else {
                Some(TcpAttemptLimiter::new(c.attempt_limits).map_err(|_| INVALID)?)
            };
            Admission::with_tcp_limits(max_connections, per_ip, attempts)
        }
        .map_err(|_| INVALID)?;
        let mut runtime = config();
        if max_rpcs_per_socket != 0 {
            runtime.max_outstanding = max_rpcs_per_socket as usize;
            runtime.writer_capacity = runtime.writer_capacity.min(runtime.max_outstanding);
        }
        if c.max_request_budget_ms != 0 {
            let cap = Duration::from_millis(c.max_request_budget_ms.into());
            if cap > runtime.max_rpc_timeout {
                return Err(INVALID);
            }
            runtime.max_rpc_timeout = cap;
        }
        runtime.validate().map_err(|_| INVALID)?;
        // SAFETY: bounded method table is borrowed for this bind only.
        let specs = unsafe { c.terminal_methods.copy(terminal::MAX_CONFIG)? };
        let terminal = terminal::Settings::parse(&specs, c.terminal_read_ms, &returning)?;
        let media = if let Some(media) = media {
            if recovery.is_some()
                || terminal.is_some()
                || c.allow_empty_returning != 0
                || bootstrap.0.len() + returning.0.len() + media::ROUTE_COUNT > MAX_ROUTES
                || bootstrap
                    .0
                    .iter()
                    .chain(&returning.0)
                    .any(|path| MediaMethod::from_path(path).is_some())
            {
                return Err(INVALID);
            }
            Some(media.open(std::str::from_utf8(&scope).map_err(|_| INVALID)?)?)
        } else {
            None
        };
        let dispatches = Arc::new(Mutex::new(Dispatches {
            closed: true,
            peer_limit: (shared.is_none() && max_rpcs_per_socket == 0)
                .then_some(sdk_server::GATEWAY_PEER_LIMIT),
            capacity: shared
                .as_ref()
                .map(|b| b.execution_limit)
                .or_else(|| (max_rpcs_per_socket != 0).then_some(MAX_SHARED_EXECUTIONS as usize)),
            ..Default::default()
        }));
        let registry = Arc::new(Registry {
            max_connections,
            execution: shared.map(|b| b.execution),
            bindings: Mutex::default(),
            policy: Mutex::default(),
            dispatches: Arc::downgrade(&dispatches),
            bootstrap,
            returning,
            allow_empty_bootstrap: c.allow_empty_bootstrap == 1,
            allow_empty_returning: c.allow_empty_returning == 1,
            permit_on_route_miss,
            recovery: recovery.clone(),
            terminal,
            media,
        });
        let factory = Arc::new(Factory(registry.clone()));
        let recovery = recovery
            .map(|b| b.service())
            .transpose()
            .map_err(|_| INTERNAL)?;
        let returning_factory = recovery.as_ref().map(|r| {
            Arc::new(RecoveryAuthenticatorFactory::new(
                Factory(registry.clone()),
                r.clone(),
            )) as Arc<dyn AuthenticatorFactory>
        });
        let mode = |mode| TcpModePolicy {
            security: Arc::new(ServerConfig {
                mode,
                carrier: Carrier::Tcp,
                server_key_id: c.server_key_id,
                scope: scope.clone(),
                private_key: Secret32::from_borrowed(private_key.expose()),
                store: (mode == Mode::Returning).then(|| Arc::new(Reject) as Arc<dyn KeyStore>),
            }),
            authenticator: if mode == Mode::Returning {
                returning_factory.clone().unwrap_or_else(|| factory.clone())
            } else {
                factory.clone()
            },
            // The provider replaces this default-deny handler only after proof.
            handler: Arc::new(ForeignHandler {
                policy: Allowlist(HashSet::new()),
                dispatches: dispatches.clone(),
            }),
        };
        let network = Network::new(Default::default()).map_err(|_| INTERNAL)?;
        let server = network
            .listen_tcp_gateway(TcpGatewayConfig {
                address,
                clock,
                admission,
                bootstrap: mode(Mode::Bootstrap),
                returning: mode(Mode::Returning),
                runtime,
                limits: Default::default(),
            })
            .map_err(|_| INTERNAL)?
            .wait(Duration::from_secs(5))
            .map_err(|_| INTERNAL)?
            .map_err(|_| INTERNAL)?;
        let port = server.local_addr().port();
        Ok((
            syntra_listener_t {
                network: Some(network),
                dispatches,
                gateway: None,
                provider: Some(Self {
                    registry,
                    server,
                    recovery,
                    group_join: Arc::default(),
                }),
            },
            port,
        ))
    }

    pub(super) fn policy(&self) -> std::sync::MutexGuard<'_, PolicyJobs> {
        self.registry.policy.lock().unwrap_or_else(|e| {
            let mut q = e.into_inner();
            q.closed = true;
            q
        })
    }

    pub(super) fn pending(&self) -> bool {
        let recovery = self.registry.recovery.as_ref().is_some_and(|r| r.close());
        let mut q = self.policy();
        q.closed = true;
        q.jobs.retain(|_, j| j.input.is_none());
        recovery || !q.jobs.is_empty()
    }

    pub(super) fn recovery_bridge(&self) -> AbiResult<&Arc<RecoveryBridge>> {
        self.registry.recovery.as_ref().ok_or(INVALID)
    }

    pub(super) fn policy_info(&self, token: u64) -> AbiResult<syntra_provider_info_t> {
        self.policy()
            .jobs
            .get(&token)
            .filter(|j| j.input.is_none() && !j.cancelled())
            .ok_or(EMPTY)?
            .binding
            .info()
    }

    pub(super) fn set_authorization_scope(
        &self,
        token: u64,
        group: Vec<u8>,
        epoch: u64,
    ) -> AbiResult<i32> {
        if group.is_empty() || epoch == 0 {
            return Err(INVALID);
        }
        let policy = self.policy();
        let job = policy
            .jobs
            .get(&token)
            .filter(|j| {
                j.authorizing && j.input.is_none() && j.binding.selector.mode == Mode::Returning
            })
            .ok_or(STALE)?;
        let _bindings = self.registry.bindings.lock().map_err(|_| INTERNAL)?;
        if job.cancelled() {
            return Err(STALE);
        }
        job.binding
            .authorization_scope
            .set(Some(AuthorizationScope { group, epoch }))
            .map_err(|_| INVALID)?;
        Ok(OK)
    }

    pub(super) fn close_group_before(
        &self,
        group: &[u8],
        epoch: u64,
        unclassified: bool,
    ) -> AbiResult<GroupJoin> {
        if self.group_join.swap(true, Ordering::AcqRel) {
            return Err(BUSY);
        }
        let mut join = GroupJoin {
            gate: self.group_join.clone(),
            sockets: SocketJoin::default(),
        };
        let mut bindings = self.registry.bindings.lock().map_err(|_| INTERNAL)?;
        bindings.retain(|_, b| b.strong_count() != 0);
        let matches = |b: Option<&Binding>| match b.and_then(|b| b.authorization_scope.get()) {
            Some(Some(scope)) => scope.group == group && scope.epoch < epoch,
            Some(None) => false,
            None => unclassified,
        };
        // Keep classification (and selector-to-binding installation) frozen
        // across the transport snapshot; also include leases beyond socket drop.
        let mut selected = HashSet::new();
        join.sockets.native = self.server.fence_gateway_sockets(|id| {
            let matched = matches(bindings.get(&id).and_then(Weak::upgrade).as_deref());
            if matched {
                selected.insert(id);
            }
            matched
        });
        for binding in bindings.values().filter_map(Weak::upgrade) {
            if matches(Some(&binding)) {
                binding.stop.cancel();
                selected.insert(binding.connection);
                join.sockets.bindings.push(Arc::downgrade(&binding));
            }
        }
        join.sockets.selected = selected;
        Ok(join)
    }

    /// Fence once and return the exact owners to join, excluding any retained terminal.
    pub(super) fn close_generation_owned(
        &self,
        handle: u64,
        epoch: u64,
        owner: Option<&[u8; 32]>,
    ) -> AbiResult<(SocketJoin, bool)> {
        let mut bindings = self.registry.bindings.lock().map_err(|_| INTERNAL)?;
        bindings.retain(|_, b| b.strong_count() != 0);
        let mut join = SocketJoin::default();
        let mut selected = HashSet::new();
        let mut retained = false;
        for binding in bindings.values().filter_map(Weak::upgrade) {
            if u64::from_be_bytes(binding.selector.handle) == handle
                && binding.selector.epoch == epoch
            {
                binding.closing.store(true, Ordering::Release);
                let host = binding.terminal_host.get().and_then(Weak::upgrade);
                let owner = if retained || binding.stopped() || binding.socket_closed.is_cancelled()
                {
                    None
                } else {
                    owner
                };
                if host.is_some_and(|h| h.fence_for_terminal_close(owner)) {
                    retained = true;
                } else {
                    binding.stop.cancel();
                    selected.insert(binding.connection);
                    join.bindings.push(Arc::downgrade(&binding));
                }
            }
        }
        join.native = self
            .server
            .fence_gateway_sockets(|id| selected.contains(&id));
        join.selected = selected;
        Ok((join, retained))
    }

    pub(super) fn notify(&self, connection: u64, payload: Vec<u8>) -> AbiResult<i32> {
        let bindings = self.registry.bindings.lock().map_err(|_| INTERNAL)?;
        let binding = bindings
            .get(&connection)
            .and_then(Weak::upgrade)
            .filter(|b| !b.stopped())
            .ok_or(STALE)?;
        let principal = binding.principal.get().ok_or(STALE)?;
        self.server
            .try_notify_connection(connection, &principal.subject, payload)
            .map_err(|e| match e {
                syntra_net::Error::Closed | syntra_net::Error::Authentication => STALE,
                _ => BUSY,
            })?;
        Ok(OK)
    }

    pub(super) fn socket_closed(&self, connection: u64) -> AbiResult<i32> {
        let bindings = self.registry.bindings.lock().map_err(|_| INTERNAL)?;
        // An issued connection ID is never reused. A removed binding has no
        // remaining socket owner; retained bindings can outlive socket drop.
        let live = bindings
            .get(&connection)
            .and_then(Weak::upgrade)
            .is_some_and(|b| !b.socket_closed.is_cancelled());
        Ok(if live { INCOMPLETE } else { OK })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::production::tests::until;
    use syntra_core::secure_channel::{generate_server_key, ClientConfig};
    use syntra_core::ErrorCode;
    use syntra_runtime::HandlerOutcome;

    const KEY: [u8; 32] = [9; 32];
    const METHOD: &[u8] = b"/test.Service/Echo";

    fn view(bytes: &[u8]) -> syntra_view_t {
        syntra_view_t {
            data: bytes.as_ptr(),
            len: bytes.len(),
        }
    }

    fn gateway(allow_empty: bool) -> (syntra_listener_t, u16, [u8; 32]) {
        gateway_with_limit(allow_empty, 0)
    }

    fn gateway_with_limit(
        allow_empty: bool,
        max_connections: u32,
    ) -> (syntra_listener_t, u16, [u8; 32]) {
        gateway_on_clock(allow_empty, max_connections, ElapsedClock::new())
    }

    fn gateway_on_clock(
        allow_empty: bool,
        max_connections: u32,
        clock: ElapsedClock,
    ) -> (syntra_listener_t, u16, [u8; 32]) {
        gateway_with_rpc_options(allow_empty, max_connections, clock, 0)
    }

    fn gateway_with_rpc_options(
        allow_empty: bool,
        max_connections: u32,
        clock: ElapsedClock,
        rpc_options: u32,
    ) -> (syntra_listener_t, u16, [u8; 32]) {
        let (secret, pin) = generate_server_key().unwrap();
        let cfg = syntra_provider_gateway_config_t {
            address: view(b"127.0.0.1:0"),
            scope: view(b"fixture"),
            private_key: view(secret.expose()),
            bootstrap_methods: view(METHOD),
            returning_methods: view(METHOD),
            server_key_id: 7,
            allow_empty_bootstrap: u32::from(allow_empty),
            allow_empty_returning: u32::from(allow_empty),
            terminal_methods: view(&[]),
            terminal_read_ms: 0,
            max_connections,
            allow_wildcard_bind: 0,
            max_connections_per_ip: 0,
            max_request_budget_ms: 0,
            attempt_limits: TcpAttemptLimits::default(),
        };
        // SAFETY: all views and config live for the call.
        let (owner, port) =
            unsafe { Control::bind_on_clock(&cfg, None, None, 0, rpc_options, clock) }.unwrap();
        (owner, port, pin)
    }

    fn dial(
        port: u16,
        pin: [u8; 32],
        mode: Mode,
        handle: u8,
        credential: Vec<u8>,
    ) -> impl Future<Output = Result<syntra_net::ClientHandle, syntra_net::Error>> {
        let returning = mode == Mode::Returning;
        syntra_net::tcp::connect(
            (std::net::Ipv4Addr::LOCALHOST, port),
            ClientConfig {
                context: Context {
                    mode,
                    carrier: Carrier::Tcp,
                    server_key_id: 7,
                    scope: b"fixture".to_vec(),
                    handle: if returning { [handle; 8] } else { [0; 8] },
                    epoch: u64::from(returning),
                },
                server_public_key: pin,
                authorization_key: returning.then(|| Secret32::from_borrowed(&KEY)),
            },
            credential,
            Default::default(),
            Default::default(),
        )
    }

    #[test]
    fn provider_route_miss_is_opt_in_and_native_completion_cannot_grant_it() {
        const MISS: &str = "/test.Service/echo";
        let rt = tokio::runtime::Runtime::new().unwrap();
        for options in [0, PERMIT_ON_ROUTE_MISS] {
            let (mut owner, port, pin) =
                gateway_with_rpc_options(true, 1, ElapsedClock::new(), options);
            owner.cleanup_queue().closed = false;
            let provider = owner.provider.as_ref().unwrap();
            let client = rt.spawn(dial(port, pin, Mode::Bootstrap, 0, vec![]));
            let (auth, stage, _) = until(|| provider.policy().take());
            assert_eq!(stage, AUTHORIZE);
            // SAFETY: taken policy ID and static approval result.
            assert_eq!(
                unsafe { provider.policy().complete(auth, OK, view(b"fixture")) },
                Ok(OK)
            );
            let client = rt.block_on(client).unwrap().unwrap();
            let conn = client.conn.clone();
            let miss = rt.spawn(async move { conn.call(MISS, vec![9], 4000).await });
            if options != 0 {
                let (token, stage, input) = until(|| owner.take().ok());
                assert_eq!(stage, ROUTE_MISS);
                assert_eq!(input, MISS.as_bytes());
                assert_eq!(
                    owner
                        .cleanup_queue()
                        .complete(token, HandlerOutcome::Payload(vec![7])),
                    Ok(OK)
                );
            }
            assert_eq!(
                rt.block_on(miss).unwrap().unwrap_err().code(),
                ErrorCode::PermissionDenied
            );
            assert!(owner.cleanup_queue().slots.is_empty());
            let conn = client.conn.clone();
            let echo = rt.spawn(async move {
                conn.call(std::str::from_utf8(METHOD).unwrap(), vec![9], 4000)
                    .await
            });
            let (token, method, payload) = until(|| owner.take().ok());
            assert_eq!(method.as_bytes(), METHOD);
            assert_eq!(payload, [9]);
            assert_eq!(
                owner
                    .cleanup_queue()
                    .complete(token, HandlerOutcome::Payload(payload)),
                Ok(OK)
            );
            assert_eq!(rt.block_on(echo).unwrap().unwrap(), [9]);
            rt.block_on(client.close());
            until(|| (owner.poll_close() == Ok(OK)).then_some(()));
        }
    }

    #[test]
    fn provider_gateway_empty_hello_is_mode_explicit_and_still_needs_authorize() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        for (allowed, mode) in [false, true]
            .into_iter()
            .flat_map(|a| [Mode::Bootstrap, Mode::Returning].map(|m| (a, m)))
        {
            let (mut owner, port, pin) = gateway(allowed);
            let provider = owner.provider.as_ref().unwrap();
            let client = rt.spawn(dial(port, pin, mode, 1, vec![]));
            if mode == Mode::Returning {
                let (id, stage, input) = until(|| provider.policy().take());
                assert_eq!(stage, LOOKUP);
                assert!(input.is_empty());
                let info = provider.policy().jobs[&id].binding.peer_info();
                assert_eq!(
                    info.ip,
                    std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped().octets()
                );
                assert_eq!(info.verified, 0);
                assert_eq!(info.handshake_hash, [0; 32]);
                assert!(provider.policy().budget(id).unwrap() <= Duration::from_secs(5));
                // SAFETY: a taken policy ID and live immutable fixture key.
                assert_eq!(
                    unsafe { provider.policy().complete(id, OK, view(&KEY)) },
                    Ok(OK)
                );
            }
            if allowed {
                let (id, stage, input) = until(|| provider.policy().take());
                assert_eq!(stage, AUTHORIZE);
                assert!(input.is_empty());
                let info = provider.policy().jobs[&id].binding.peer_info();
                assert_eq!(
                    info.ip,
                    std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped().octets()
                );
                assert_eq!(info.verified, 1);
                assert_ne!(info.handshake_hash, [0; 32]);
                assert!(provider.policy().budget(id).unwrap() <= Duration::from_secs(15));
                let connection = provider.policy().jobs[&id].binding.connection;
                assert_ne!(connection, 0);
                assert_eq!(provider.socket_closed(connection), Ok(INCOMPLETE));
                assert_eq!(provider.notify(connection, Vec::new()), Err(STALE));
                assert!(!client.is_finished(), "Ready arrived before authorization");
                // SAFETY: a taken policy ID and a static principal view.
                assert_eq!(
                    unsafe { provider.policy().complete(id, OK, view(b"accepted")) },
                    Ok(OK)
                );
                let connected = rt.block_on(client).unwrap().unwrap();
                rt.block_on(connected.close());
                until(|| (provider.socket_closed(connection) == Ok(OK)).then_some(()));
            } else {
                assert!(rt.block_on(client).unwrap().is_err());
                assert!(provider.policy().jobs.is_empty());
            }
            until(|| (owner.poll_close() == Ok(OK)).then_some(()));
        }
    }

    #[test]
    fn provider_gateway_connection_limit_holds_through_ready_until_socket_retires() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (mut owner, port, pin) = gateway_with_limit(true, 1);
        let provider = owner.provider.as_ref().unwrap();
        let authorize = || {
            let (id, stage, _) = until(|| provider.policy().take());
            assert_eq!(stage, AUTHORIZE);
            // SAFETY: taken fixture ID and static bytes.
            assert_eq!(
                unsafe { provider.policy().complete(id, OK, view(b"fixture")) },
                Ok(OK)
            );
        };
        let first = rt.spawn(dial(port, pin, Mode::Bootstrap, 1, vec![]));
        authorize();
        let first = rt.block_on(first).unwrap().unwrap();
        let mut second = rt.spawn(dial(port, pin, Mode::Bootstrap, 1, vec![]));
        rt.block_on(async {
            assert!(tokio::time::timeout(Duration::from_millis(60), &mut second)
                .await
                .is_err());
        });
        assert_eq!(provider.server.status().admitted, 1);
        assert!(provider.policy().jobs.is_empty());
        rt.block_on(first.close());
        authorize();
        let second = rt.block_on(second).unwrap().unwrap();
        rt.block_on(second.close());
        until(|| (owner.poll_close() == Ok(OK)).then_some(()));
    }

    #[test]
    fn provider_gateway_group_close_counts_native_and_pending_work_once() {
        use std::io::Read;
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (mut owner, port, pin) = gateway_with_limit(false, 2);
        let provider = owner.provider.as_ref().unwrap();
        let mut raw = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        raw.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        until(|| (provider.server.status().admitted == 1).then_some(()));
        assert!(provider.registry.bindings.lock().unwrap().is_empty());
        let join = provider.close_group_before(b"group", 2, false).unwrap();
        assert!(join.sockets.selected.is_empty());
        assert!(join.sockets.done());
        drop(join);
        assert_eq!(provider.server.status().admitted, 1);

        let client = rt.spawn(dial(port, pin, Mode::Returning, 1, vec![1]));
        let (lookup, stage, _) = until(|| provider.policy().take());
        assert_eq!(stage, LOOKUP);
        let lookup_socket = provider.policy().jobs[&lookup].binding.connection;
        let join = provider.close_group_before(b"group", 2, true).unwrap();
        // At the configured cap, include the raw accept; the lookup is selected
        // once even though both registries own it.
        assert_ne!(lookup_socket, 1);
        assert_eq!(join.sockets.selected, HashSet::from([1, lookup_socket]));
        assert_eq!(join.sockets.native.len(), 2);
        assert!(matches!(
            provider.close_group_before(b"group", 2, true),
            Err(BUSY)
        ));
        assert_eq!(raw.read(&mut [0]).unwrap(), 0);
        assert!(rt.block_on(client).unwrap().is_err());
        until(|| {
            join.sockets
                .native
                .iter()
                .all(CancelToken::is_cancelled)
                .then_some(())
        });
        assert!(!join.sockets.done());
        drop(join); // A timed-out wait releases the group gate, not the fence.

        let retry = provider.close_group_before(b"group", 2, true).unwrap();
        assert_eq!(retry.sockets.selected, HashSet::from([lookup_socket]));
        assert!(!retry.sockets.done());
        // SAFETY: taken fixture lookup and static bytes.
        assert_eq!(
            unsafe { provider.policy().complete(lookup, OK, view(&KEY)) },
            Ok(STALE)
        );
        assert!(retry.sockets.done());
        drop(retry);
        let empty = provider.close_group_before(b"group", 2, true).unwrap();
        assert!(empty.sockets.selected.is_empty());
        assert!(empty.sockets.done());
        until(|| (owner.poll_close() == Ok(OK)).then_some(()));
    }

    #[test]
    fn provider_gateway_local_authority_survives_elapsed_gap_but_closes_when_invalid() {
        use std::sync::atomic::AtomicU64;
        use syntra_runtime::elapsed::ElapsedSource;

        #[derive(Default)]
        struct Seconds(AtomicU64);
        impl ElapsedSource for Seconds {
            fn elapsed(&self) -> Option<Duration> {
                Some(Duration::from_secs(self.0.load(Ordering::SeqCst)))
            }
        }

        let rt = tokio::runtime::Runtime::new().unwrap();
        for fault in ["revoke", "continuity", "age"] {
            let time = Arc::new(Seconds::default());
            let clock = ElapsedClock::with_source(time.clone());
            let (mut owner, port, pin) = gateway_on_clock(false, 1, clock.clone());
            let provider = owner.provider.as_ref().unwrap();
            let handle = [1; 8];
            let client = rt.spawn(dial(port, pin, Mode::Returning, handle[0], vec![1]));
            let (lookup, stage, _) = until(|| provider.policy().take());
            assert_eq!(stage, LOOKUP);
            // SAFETY: taken policy IDs and static byte views.
            assert_eq!(
                unsafe { provider.policy().complete(lookup, OK, view(&KEY)) },
                Ok(OK)
            );
            let (authorize, stage, _) = until(|| provider.policy().take());
            assert_eq!(stage, AUTHORIZE);
            let connection = provider.policy().jobs[&authorize].binding.connection;
            assert_eq!(
                unsafe { provider.policy().complete(authorize, OK, view(b"fixture")) },
                Ok(OK)
            );
            let client = rt.block_on(client).unwrap().unwrap();
            until(|| (provider.server.status().ready == 1).then_some(()));

            // Advance only the listener's continuous time, past the former
            // synthetic 1.2 s window but inside the record and channel limits.
            time.0.store(4, Ordering::SeqCst);
            clock.wake();
            assert_eq!(provider.notify(connection, vec![7]), Ok(OK));
            let notification = || {
                rt.block_on(async {
                    tokio::time::timeout(Duration::from_secs(2), client.conn.next_notification())
                        .await
                        .unwrap()
                })
            };
            assert_eq!(
                notification(),
                Some(vec![7]),
                "{fault}: live local authority lost after the elapsed gap"
            );

            // No RPC or carrier input to wake the idle reader.
            match fault {
                "revoke" => {
                    let (join, retained) = provider
                        .close_generation_owned(u64::from_be_bytes(handle), 1, None)
                        .unwrap();
                    assert_eq!(join.selected.len(), 1);
                    assert!(!retained);
                    until(|| join.done().then_some(()));
                }
                "continuity" => clock.invalidate(),
                "age" => {
                    time.0.store(24 * 60 * 60, Ordering::SeqCst);
                    clock.wake();
                }
                _ => unreachable!(),
            }
            until(|| (provider.socket_closed(connection) == Ok(OK)).then_some(()));
            assert_eq!(
                notification(),
                None,
                "{fault}: retired socket delivered output"
            );
            rt.block_on(client.close());
            until(|| (owner.poll_close() == Ok(OK)).then_some(()));
        }
    }

    #[test]
    fn provider_gateway_wildcard_requires_explicit_finite_bound() {
        for address in [b"0.0.0.0:0".as_slice(), b"[::]:0"] {
            assert!(bind_address(address, 0, 4).is_err());
            assert!(bind_address(address, 1, 0).is_err());
            assert!(bind_address(address, 1, 257).is_err());
            let (address, cap) = bind_address(address, 1, 256).unwrap();
            assert!(address.ip().is_unspecified());
            assert_eq!(cap, 256);
        }
        for address in [
            b"[::ffff:0.0.0.0]:0".as_slice(),
            b"[::ffff:224.0.0.1]:0",
            b"[fe80::1%1]:0",
            b"localhost:0",
        ] {
            assert!(bind_address(address, 1, 4).is_err());
        }
        assert_eq!(bind_address(b"127.0.0.1:0", 0, 0).unwrap().1, LIMIT);
    }

    #[test]
    fn provider_gateway_policy_admission_is_bounded_across_cancelled_handshakes() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (mut owner, port, pin) = gateway(false);
        let provider = owner.provider.as_ref().unwrap();
        let mut active = Vec::new();
        for handle in 1..=MAX_POLICY as u8 {
            let client = rt.spawn(dial(port, pin, Mode::Returning, handle, vec![1]));
            let (id, stage, _) = until(|| provider.policy().take());
            assert_eq!(stage, LOOKUP);
            let h = u64::from_be_bytes([handle; 8]);
            let (join, _) = provider.close_generation_owned(h, 1, None).unwrap();
            assert_eq!(join.selected.len(), 1);
            assert!(!join.done());
            assert!(rt.block_on(client).unwrap().is_err());
            // Taking a lookup transfers its execution ownership until explicit ack.
            active.push((id, h));
        }
        let excess = rt.block_on(dial(port, pin, Mode::Returning, 99, vec![1]));
        assert!(excess.is_err());
        assert_eq!(provider.policy().jobs.len(), MAX_POLICY);
        for (id, h) in active {
            let (retry, _) = provider.close_generation_owned(h, 1, None).unwrap();
            assert_eq!(retry.selected.len(), 1);
            assert!(!retry.done());
            // SAFETY: taken policy ID and a static view.
            assert_eq!(
                unsafe { provider.policy().complete(id, OK, view(&KEY)) },
                Ok(STALE)
            );
            until(|| retry.done().then_some(()));
            let (empty, _) = provider.close_generation_owned(h, 1, None).unwrap();
            assert!(empty.selected.is_empty());
        }
        until(|| (owner.poll_close() == Ok(OK)).then_some(()));
    }
}
