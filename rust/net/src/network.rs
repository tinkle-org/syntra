//! Owned native networking. No caller Tokio runtime is needed, including for RPCs.
//!
//! `Network` owns a configured I/O/time-enabled worker pool. Clients delegate all
//! reconnection, jitter and generation fencing to `ReconnectingClient`; listeners
//! use the carrier drivers and retain whole host handles until teardown completes.
//! Connector futures must obey the cancellation/nonblocking contract in `client`.
//! No operation is replayed. Dropping an operation only discards its result.
//!
//! Shutdown is abortive, not an assertion about remote effects. A timed-out shutdown
//! retains the runtime and its supervisors. Drop transfers the OS join owner to a
//! process registry, observable/reapable with `retired_networks`. Runtime destruction
//! happens only on its dedicated OS owner thread, never on a Tokio worker. A stuck
//! synchronous callback can therefore keep an explicitly reported owner alive.

use crate::client::{
    CallError, CloseOutcome, GenerationValue, LifecycleStatus, ReconnectConfig, ReconnectingClient,
};
#[cfg(feature = "http")]
use crate::http;
use crate::{
    tcp, AuthenticatorFactory, ClientHandle, Error, EstablishmentBudget, HostHandle, Limits,
    TransportShutdown,
};
#[cfg(feature = "websocket")]
use crate::{tls, websocket};
use futures_util::task::AtomicWaker;
use std::{
    collections::BTreeMap,
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak,
    },
    task::{Context, Poll},
    thread,
    time::{Duration, Instant},
};
use syntra_core::secure_channel::{Carrier, ClientConfig, ServerConfig};
use syntra_runtime::{elapsed::ElapsedFailure, ConnectionConfig, Handler, Host, ShutdownPhase};
use tokio::{
    runtime::{Builder, Handle},
    sync::{broadcast, mpsc, watch, OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
};

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bounds are counts, not byte-memory limits. Application callbacks must not block
/// async workers. Blocking pool threads are separately bounded and joined on exit.
#[derive(Clone, Debug)]
pub struct NetworkConfig {
    pub worker_threads: usize,
    pub max_blocking_threads: usize,
    /// Shared bound for client/listener supervisors and outstanding RPC jobs.
    /// Exhaustion rejects admission before work starts with `Error::Configuration`.
    pub maximum_operations: usize,
    pub event_capacity: usize,
    pub close_grace: Duration,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            worker_threads: 2,
            max_blocking_threads: 4,
            maximum_operations: 256,
            event_capacity: 128,
            close_grace: Duration::from_secs(1),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetworkEvent {
    ClientStarted,
    ClientStopped,
    ListenerStarted(SocketAddr),
    ConnectionReady(SocketAddr),
    ConnectionRejected(SocketAddr),
    ListenerStopped(SocketAddr),
    Stopping,
    Stopped,
    /// A supervisor panicked or an owned service reported task failure.
    SupervisorFailed,
}

/// Bounded event log; lag is explicit in Tokio's `Lagged` error. Client lifecycle
/// state is separately available through its owned status snapshots/watch.
pub struct Events(broadcast::Receiver<NetworkEvent>);
impl Events {
    pub fn try_recv(&mut self) -> Result<NetworkEvent, broadcast::error::TryRecvError> {
        self.0.try_recv()
    }
    pub async fn recv(&mut self) -> Result<NetworkEvent, broadcast::error::RecvError> {
        self.0.recv().await
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShutdownReport {
    /// Includes runtime destruction and completion of its blocking workers.
    pub complete: bool,
    pub pending_operations: usize,
    pub failed_supervisors: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetworkStatus {
    pub paused: bool,
    pub network_available: bool,
    pub stopping: bool,
    pub shutdown: ShutdownReport,
}

struct ResultCell<T> {
    value: Mutex<Slot<T>>,
    changed: Condvar,
    waker: AtomicWaker,
}

pub(crate) type ResultCredit = (OwnedSemaphorePermit, OwnedSemaphorePermit);

struct Slot<T> {
    result: Option<Result<T, WaitError>>,
    // Shared by job and observer: abandoning a mutation cannot free its charge
    // early, and completing a job cannot free an unread result's charge.
    credit: Option<ResultCredit>,
}

impl<T> Slot<T> {
    fn take(&mut self) -> Option<Result<T, WaitError>> {
        let result = self.result.take()?;
        self.credit.take();
        Some(result)
    }
}

/// A result driven on the library pool, usable from std threads or any executor.
/// `wait` refuses to block inside a Tokio context (including library callbacks).
pub struct Operation<T>(Arc<ResultCell<T>>);

pub type CallOperation = Operation<Result<GenerationValue<Vec<u8>>, CallError>>;

pub(crate) enum CallTimeout {
    Millis(u32),
    #[cfg(feature = "media")]
    Until(syntra_runtime::elapsed::ElapsedDeadline),
}

impl CallTimeout {
    fn millis(&self) -> Result<u32, ElapsedFailure> {
        match self {
            Self::Millis(ms) => Ok(*ms),
            #[cfg(feature = "media")]
            Self::Until(end) => {
                let left = end.remaining()?;
                // Never round up or pass zero: zero starts a fresh default budget.
                match left.as_millis() {
                    0 => Err(ElapsedFailure::Deadline),
                    ms => Ok(u32::try_from(ms).unwrap_or(u32::MAX)),
                }
            }
        }
    }

    fn dispatch_millis(&self) -> Result<u32, syntra_core::SyntraError> {
        self.millis().map_err(|failure| {
            let message = match failure {
                ElapsedFailure::Deadline => "expired before dispatch",
                ElapsedFailure::ContinuityLost => "elapsed clock continuity lost before dispatch",
            };
            syntra_core::SyntraError::DeadlineExceeded(message.into())
        })
    }
}
pub type DialFuture = Pin<Box<dyn Future<Output = Result<ClientHandle, Error>> + Send>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WaitError {
    #[error("managed operation wait timed out; its owner remains supervised")]
    Timeout,
    #[error("blocking wait is not allowed in a Tokio context; await the operation instead")]
    WouldBlockRuntime,
    /// The supervised producer panicked or was unexpectedly cancelled.
    #[error("managed operation owner failed")]
    OwnerFailed,
}

impl<T> Operation<T> {
    /// Consume a completed result without blocking or installing a waker.
    pub fn try_take(&mut self) -> Option<Result<T, WaitError>> {
        lock(&self.0.value).take()
    }

    pub fn wait(self, timeout: Duration) -> Result<T, WaitError> {
        if Handle::try_current().is_ok() {
            return Err(WaitError::WouldBlockRuntime);
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(WaitError::Timeout)?;
        let mut value = lock(&self.0.value);
        loop {
            if let Some(value) = value.take() {
                return value;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(WaitError::Timeout);
            }
            value = self
                .0
                .changed
                .wait_timeout(value, remaining)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl<T> Future for Operation<T> {
    type Output = Result<T, WaitError>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.0.waker.register(cx.waker());
        match lock(&self.0.value).take() {
            Some(value) => Poll::Ready(value),
            None => Poll::Pending,
        }
    }
}

struct ResultSender<T> {
    cell: Arc<ResultCell<T>>,
    sent: bool,
}
impl<T> Drop for ResultSender<T> {
    fn drop(&mut self) {
        if !self.sent {
            lock(&self.cell.value).result = Some(Err(WaitError::OwnerFailed));
            self.cell.changed.notify_all();
            self.cell.waker.wake();
        }
    }
}

fn result_pair<T>() -> (Operation<T>, ResultSender<T>) {
    let cell = Arc::new(ResultCell {
        value: Mutex::new(Slot {
            result: None,
            credit: None,
        }),
        changed: Condvar::new(),
        waker: AtomicWaker::new(),
    });
    (Operation(cell.clone()), ResultSender { cell, sent: false })
}
fn deliver<T>(mut sender: ResultSender<T>, value: T) {
    lock(&sender.cell.value).result = Some(Ok(value));
    sender.sent = true;
    sender.cell.changed.notify_all();
    sender.cell.waker.wake();
}

#[derive(Clone, Copy, Default)]
struct Controls {
    revision: u64,
    paused: bool,
    offline: bool,
    stopped: bool,
}
trait Controlled: Send + Sync {
    fn apply(&self, controls: Controls);
}
struct State {
    controls: Controls,
    services: Vec<Weak<dyn Controlled>>,
    report: ShutdownReport,
    latest_listener_exit: Option<ListenerExit>,
}
type Job = Pin<Box<dyn Future<Output = ()> + Send>>;
struct Shared {
    state: Mutex<State>,
    completed: Condvar,
    changed: watch::Sender<Controls>,
    jobs: mpsc::Sender<Job>,
    admission: Arc<Semaphore>,
    events: broadcast::Sender<NetworkEvent>,
    grace: Duration,
}

impl Shared {
    // Serializes task admission with stop. No futures or callbacks are polled here.
    fn submit(&self, job: impl Future<Output = ()> + Send + 'static) -> Result<(), Error> {
        let mut state = lock(&self.state);
        if state.controls.stopped {
            return Err(Error::Closed);
        }
        let permit = self
            .admission
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Configuration)?;
        self.jobs
            .try_send(Box::pin(async move {
                let _permit = permit;
                job.await;
            }))
            .map_err(|_| Error::Configuration)?;
        state.report.pending_operations += 1;
        Ok(())
    }

    fn register(&self, service: Arc<dyn Controlled>) {
        let mut state = lock(&self.state);
        state.services.retain(|s| s.strong_count() != 0);
        service.apply(state.controls);
        state.services.push(Arc::downgrade(&service));
    }

    fn control(&self, update: impl FnOnce(&mut Controls)) {
        let mut state = lock(&self.state);
        if state.controls.stopped {
            return;
        }
        update(&mut state.controls);
        match state.controls.revision.checked_add(1) {
            Some(next) => state.controls.revision = next,
            None => state.controls.stopped = true,
        }
        for service in state.services.iter().filter_map(Weak::upgrade) {
            service.apply(state.controls);
        }
        self.changed.send_replace(state.controls);
        if state.controls.stopped {
            let _ = self.events.send(NetworkEvent::Stopping);
        }
    }
}

/// Non-clone runtime owner. Client/server handles are thread-safe and cloneable.
/// Dropping this owner stops all its services, even if handles remain elsewhere.
pub struct Network {
    shared: Arc<Shared>,
    owner: Option<thread::JoinHandle<()>>,
}

impl Network {
    pub fn new(config: NetworkConfig) -> Result<Self, Error> {
        if config.worker_threads == 0
            || config.worker_threads > 256
            || config.max_blocking_threads == 0
            || config.max_blocking_threads > 1024
            || config.maximum_operations == 0
            || config.maximum_operations > 1_000_000
            || config.event_capacity == 0
            || config.event_capacity > 1_000_000
            || config.close_grace.is_zero()
            || config.close_grace > syntra_runtime::MAX_CLOSE_GRACE
        {
            return Err(Error::Configuration);
        }
        let _ = retired_networks();
        let (ready, receive) = std::sync::mpsc::sync_channel(1);
        let owner = thread::Builder::new()
            .name("syntra-net-owner".into())
            .spawn(move || {
                let runtime = match Builder::new_multi_thread()
                    .worker_threads(config.worker_threads)
                    .max_blocking_threads(config.max_blocking_threads)
                    .thread_name("syntra-net-worker")
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready.send(Err(Error::Io(error)));
                        return;
                    }
                };
                let (jobs, receiver) = mpsc::channel(config.maximum_operations);
                let (changed, _) = watch::channel(Controls::default());
                let (events, _) = broadcast::channel(config.event_capacity);
                let shared = Arc::new(Shared {
                    state: Mutex::new(State {
                        controls: Controls::default(),
                        services: Vec::new(),
                        report: ShutdownReport::default(),
                        latest_listener_exit: None,
                    }),
                    completed: Condvar::new(),
                    changed,
                    jobs,
                    admission: Arc::new(Semaphore::new(config.maximum_operations)),
                    events,
                    grace: config.close_grace,
                });
                if ready.send(Ok(shared.clone())).is_err() {
                    return;
                }
                runtime.block_on(supervise(shared.clone(), receiver));
                // Never shutdown_timeout/background: they can leave blocking jobs alive.
                // This thread retains runtime ownership even if a bounded waiter left.
                drop(runtime);
                lock(&shared.state).report.complete = true;
                let _ = shared.events.send(NetworkEvent::Stopped);
                shared.completed.notify_all();
            })?;
        match receive.recv() {
            Ok(Ok(shared)) => Ok(Self {
                shared,
                owner: Some(owner),
            }),
            Ok(Err(error)) => {
                let _ = owner.join();
                Err(error)
            }
            Err(_) => {
                let _ = owner.join();
                Err(Error::Closed)
            }
        }
    }

    pub fn events(&self) -> Events {
        Events(self.shared.events.subscribe())
    }
    pub fn report(&self) -> ShutdownReport {
        lock(&self.shared.state).report
    }

    /// Bridge handoff for a Network dedicated to one listener. Read after its
    /// bind operation succeeds; multi-listener callers use their ManagedServer.
    #[doc(hidden)]
    pub fn latest_listener_exit(&self) -> Option<ListenerExit> {
        lock(&self.shared.state).latest_listener_exit.clone()
    }
    pub fn status(&self) -> NetworkStatus {
        let state = lock(&self.shared.state);
        NetworkStatus {
            paused: state.controls.paused,
            network_available: !state.controls.offline,
            stopping: state.controls.stopped,
            shutdown: state.report,
        }
    }
    /// Retire active connections and cancel partial handshakes. Resume establishes
    /// fresh channels; it does not replay RPCs or restore recovery subscriptions.
    pub fn pause(&self) {
        self.shared.control(|c| c.paused = true);
    }
    pub fn resume(&self) {
        self.shared.control(|c| c.paused = false);
    }
    pub fn network_available(&self, available: bool) {
        self.shared.control(|c| c.offline = !available);
    }
    pub fn stop(&self) {
        self.shared.control(|c| c.stopped = true);
    }

    /// Bound caller waiting, not resource ownership. On a Tokio thread this signals
    /// stop and returns immediately, avoiding self-join and single-worker deadlock.
    /// Repeated waits do not extend any connection's first shutdown grace budget.
    pub fn shutdown(&mut self, timeout: Duration) -> ShutdownReport {
        self.stop();
        let report = self.wait_stopped(timeout);
        if report.complete
            && self
                .owner
                .as_ref()
                .is_some_and(thread::JoinHandle::is_finished)
        {
            if let Some(owner) = self.owner.take() {
                let _ = owner.join();
            }
        }
        report
    }

    pub(crate) fn wait_stopped(&self, timeout: Duration) -> ShutdownReport {
        if Handle::try_current().is_ok() {
            return self.report();
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(Instant::now);
        let mut state = lock(&self.shared.state);
        while !state.report.complete {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            state = self
                .shared
                .completed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        state.report
    }

    /// The connector creates fresh security inputs per attempt. Its routes and
    /// trust policy are application-provisioned; no implicit carrier fallback.
    /// Completion returns the manager, not Core readiness. Observe its status
    /// separately; RPC admission never waits for or migrates into readiness.
    pub fn client<F, Fut>(
        &self,
        config: ReconnectConfig,
        connector: F,
    ) -> Result<Operation<Result<ManagedClient, Error>>, Error>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ClientHandle, Error>> + Send + 'static,
    {
        self.client_inner(config, move |_| connector())
    }

    /// Give every attempt the reconnect owner's original absolute budget. Carry
    /// it through dial, carrier setup and protected readiness without resetting it.
    /// Registration, controls and teardown use the same owner path as `client`.
    pub fn client_with_budget<F, Fut>(
        &self,
        config: ReconnectConfig,
        connector: F,
    ) -> Result<Operation<Result<ManagedClient, Error>>, Error>
    where
        F: Fn(EstablishmentBudget) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ClientHandle, Error>> + Send + 'static,
    {
        self.client_inner(config, connector)
    }

    fn client_inner<F, Fut>(
        &self,
        config: ReconnectConfig,
        connector: F,
    ) -> Result<Operation<Result<ManagedClient, Error>>, Error>
    where
        F: Fn(EstablishmentBudget) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ClientHandle, Error>> + Send + 'static,
    {
        self.client_from_factory(config, move |cfg| {
            ReconnectingClient::new_with_budget(cfg, connector)
        })
    }

    pub(crate) fn client_from_factory(
        &self,
        config: ReconnectConfig,
        create: impl FnOnce(ReconnectConfig) -> Result<ReconnectingClient, Error> + Send + 'static,
    ) -> Result<Operation<Result<ManagedClient, Error>>, Error> {
        config.validate()?;
        let (operation, result) = result_pair();
        let network = self.shared.clone();
        // Reserve before constructing ReconnectingClient: even creation racing
        // shutdown or operation admission failure cannot orphan its owner task.
        self.shared.submit(async move {
            let owned = {
                // Registration and initial controls form one admission decision.
                // A constructor on a paused/stopped pool cannot transiently dial
                // on a second worker before register has applied its pause fence.
                let mut state = lock(&network.state);
                let mut config = config;
                config.start_paused |= state.controls.paused || state.controls.stopped;
                config.initial_network_available &= !state.controls.offline;
                let reconnect = match create(config) {
                    Ok(client) => client,
                    Err(error) => {
                        deliver(result, Err(error));
                        return;
                    }
                };
                let status = reconnect.subscribe_status();
                let owned = Arc::new(ClientState {
                    client: Mutex::new(Some(Arc::new(reconnect))),
                    status: Mutex::new(status),
                });
                if state.controls.stopped {
                    owned.apply(state.controls);
                }
                state.services.retain(|s| s.strong_count() != 0);
                let service: Arc<dyn Controlled> = owned.clone();
                state.services.push(Arc::downgrade(&service));
                owned
            };
            deliver(
                result,
                Ok(ManagedClient {
                    state: owned.clone(),
                    network: network.clone(),
                }),
            );
            let _ = network.events.send(NetworkEvent::ClientStarted);
            let mut controls = network.changed.subscribe();
            let mut lifecycle = lock(&owned.status).clone();
            loop {
                let stopped = controls.borrow_and_update().stopped;
                if stopped
                    || matches!(
                        lifecycle.snapshot(),
                        LifecycleStatus::Stopping
                            | LifecycleStatus::Stopped
                            | LifecycleStatus::ShutdownIncomplete
                            | LifecycleStatus::Retired(_)
                    )
                {
                    break;
                }
                tokio::select! {
                    _ = controls.changed() => {},
                    _ = lifecycle.changed() => {},
                }
            }
            let active = lock(&owned.client).take();
            if let Some(mut active) = active {
                active.stop();
                // Forwarded calls release their Arc after the stop fence. Never
                // detach the reconnect owner's JoinHandle when a waiter times out.
                loop {
                    match Arc::try_unwrap(active) {
                        Ok(mut reconnect) => {
                            loop {
                                match reconnect.close_outcome().await {
                                    CloseOutcome::Pending => {}
                                    CloseOutcome::Complete(Ok(())) => break,
                                    CloseOutcome::Complete(Err(_)) => {
                                        let mut state = lock(&network.state);
                                        state.report.failed_supervisors =
                                            state.report.failed_supervisors.saturating_add(1);
                                        let _ = network.events.send(NetworkEvent::SupervisorFailed);
                                        break;
                                    }
                                }
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                            break;
                        }
                        Err(retained) => {
                            active = retained;
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }
                }
            }
            let _ = network.events.send(NetworkEvent::ClientStopped);
        })?;
        Ok(operation)
    }

    /// Bind and supervise concurrent encrypted TCP connections. The returned
    /// operation and all socket work run on the owned pool, not the caller executor.
    pub fn listen_tcp(
        &self,
        config: TcpServerConfig,
    ) -> Result<Operation<Result<ManagedServer, Error>>, Error> {
        self.listen_tcp_impl(config, None)
    }

    /// Accept Bootstrap and Returning peers on one protected TCP address. The
    /// first flight selects one fixed policy; failure never retries another mode.
    pub fn listen_tcp_gateway(
        &self,
        config: TcpGatewayConfig,
    ) -> Result<Operation<Result<ManagedServer, Error>>, Error> {
        use syntra_core::secure_channel::{Mode, MAX_SCOPE_BYTES};
        let returning = &config.returning.security;
        let bootstrap = &config.bootstrap.security;
        if returning.mode != Mode::Returning
            || bootstrap.mode != Mode::Bootstrap
            || bootstrap.carrier != Carrier::Tcp
            || returning.carrier != Carrier::Tcp
            || returning.scope != bootstrap.scope
            || returning.scope.is_empty()
            || returning.scope.len() > MAX_SCOPE_BYTES
            || std::str::from_utf8(&returning.scope).is_err()
            || returning.server_key_id != bootstrap.server_key_id
            || returning.private_key.expose() != bootstrap.private_key.expose()
            || returning.store.is_none()
            || bootstrap.store.is_some()
        {
            return Err(Error::Configuration);
        }
        for policy in [&config.returning, &config.bootstrap] {
            policy
                .authenticator
                .validate_server_config(&policy.security)
                .map_err(|_| Error::Authentication)?;
        }
        self.listen_tcp_impl(
            TcpServerConfig {
                address: config.address,
                admission: config.admission,
                security: config.returning.security,
                authenticator: config.returning.authenticator,
                handler: config.returning.handler,
                runtime: config.runtime,
                limits: config.limits,
            },
            Some((config.bootstrap, config.clock)),
        )
    }

    fn listen_tcp_impl(
        &self,
        config: TcpServerConfig,
        bootstrap: Option<(TcpModePolicy, syntra_runtime::elapsed::ElapsedClock)>,
    ) -> Result<Operation<Result<ManagedServer, Error>>, Error> {
        config.limits.validate(&config.runtime)?;
        if config.security.carrier != Carrier::Tcp {
            return Err(Error::Configuration);
        }
        self.listen(async move {
            let listener = tcp::Listener::bind(config.address, config.admission.maximum).await?;
            Ok(TcpAcceptor {
                listener,
                bootstrap,
                settings: ServerSettings {
                    admission: config.admission,
                    security: config.security,
                    authenticator: config.authenticator,
                    handler: config.handler,
                    runtime: config.runtime,
                    limits: config.limits,
                },
            })
        })
    }

    /// Bind native WS on an explicit loopback address. Both the actual socket
    /// binding and every accepted peer are checked. No TLS claim is made.
    #[cfg(feature = "websocket")]
    pub fn listen_ws(
        &self,
        config: WebSocketServerConfig,
    ) -> Result<Operation<Result<ManagedServer, Error>>, Error> {
        if !matches!(config.tls, WebSocketTls::Loopback)
            || config.security.carrier != Carrier::WebSocket
            || !config.address.ip().is_loopback()
        {
            return Err(Error::Configuration);
        }
        self.listen_websocket(config)
    }

    /// Bind WSS using a trusted application TLS provider and provisioned local
    /// authority. TLS 1.3, upgrade, Noise and readiness share the budget created
    /// when the socket is accepted, before it waits for shared admission.
    #[cfg(feature = "websocket")]
    pub fn listen_wss(
        &self,
        config: WebSocketServerConfig,
    ) -> Result<Operation<Result<ManagedServer, Error>>, Error> {
        if !matches!(config.tls, WebSocketTls::Provider { .. })
            || config.security.carrier != Carrier::SecureWebSocket
        {
            return Err(Error::Configuration);
        }
        self.listen_websocket(config)
    }

    #[cfg(feature = "websocket")]
    fn listen_websocket(
        &self,
        config: WebSocketServerConfig,
    ) -> Result<Operation<Result<ManagedServer, Error>>, Error> {
        config.limits.validate(&config.runtime)?;
        self.listen(async move {
            let socket = tokio::net::TcpListener::bind(config.address).await?;
            let loopback = matches!(config.tls, WebSocketTls::Loopback);
            if loopback && !socket.local_addr()?.ip().is_loopback() {
                return Err(Error::Configuration);
            }
            Ok(WebSocketAcceptor {
                socket,
                local_admission: Arc::new(Semaphore::new(config.admission.maximum)),
                tls: config.tls,
                settings: ServerSettings {
                    admission: config.admission,
                    security: config.security,
                    authenticator: config.authenticator,
                    handler: config.handler,
                    runtime: config.runtime,
                    limits: config.limits,
                },
            })
        })
    }

    fn listen<A: Acceptor>(
        &self,
        bind: impl Future<Output = Result<A, Error>> + Send + 'static,
    ) -> Result<Operation<Result<ManagedServer, Error>>, Error> {
        let (operation, result) = result_pair();
        let network = self.shared.clone();
        self.shared.submit(async move {
            let acceptor = match bind.await {
                Ok(acceptor) => acceptor,
                Err(error) => {
                    deliver(result, Err(error));
                    return;
                }
            };
            let address = match acceptor.local_addr() {
                Ok(address) => address,
                Err(error) => {
                    deliver(result, Err(error));
                    return;
                }
            };
            let (controls, _) = watch::channel(Controls::default());
            let state = Arc::new(ServerState {
                controls,
                hosts: Mutex::new(BTreeMap::new()),
                status: Mutex::new(ServerStatus::default()),
                next_socket: AtomicU64::new(0),
                gateway_sockets: Mutex::default(),
                exit: ListenerExit::new(),
            });
            network.register(state.clone());
            lock(&network.state).latest_listener_exit = Some(state.exit.clone());
            let _exit_on_failure = ListenerExitGuard(state.exit.clone());
            let run = serve(acceptor, state.clone(), network.clone(), address);
            deliver(
                result,
                Ok(ManagedServer {
                    state: state.clone(),
                    address,
                }),
            );
            let _ = network.events.send(NetworkEvent::ListenerStarted(address));
            run.await;
        })?;
        Ok(operation)
    }

    /// Own an opt-in candidate HTTP association registry on this worker pool.
    /// The explicit Http binding requires no outer TLS; integral Noise remains
    /// mandatory. Completion means bound/registered, not a ready association.
    #[cfg(feature = "http")]
    pub fn listen_http(
        &self,
        config: http::ServerConfig,
    ) -> Result<Operation<Result<ManagedHttpServer, Error>>, Error> {
        if config.security.carrier != Carrier::Http || config.tls.is_some() {
            return Err(Error::Configuration);
        }
        self.listen_http_candidate(config)
    }

    /// Own an opt-in candidate HTTPS registry using the configured trusted
    /// application TLS provider on both streams. No plaintext or carrier fallback.
    #[cfg(feature = "http")]
    pub fn listen_https(
        &self,
        config: http::ServerConfig,
    ) -> Result<Operation<Result<ManagedHttpServer, Error>>, Error> {
        if config.security.carrier != Carrier::Https || config.tls.is_none() {
            return Err(Error::Configuration);
        }
        self.listen_http_candidate(config)
    }

    #[cfg(feature = "http")]
    fn listen_http_candidate(
        &self,
        config: http::ServerConfig,
    ) -> Result<Operation<Result<ManagedHttpServer, Error>>, Error> {
        config.validate()?;
        let (operation, result) = result_pair();
        let network = self.shared.clone();
        self.shared.submit(async move {
            let (handle, run) = match http::bind(config).await {
                Ok(bound) => bound,
                Err(error) => {
                    deliver(result, Err(error));
                    return;
                }
            };
            let address = handle.local_addr();
            let state = Arc::new(HttpState {
                handle,
                controls: Mutex::new(HttpControls::default()),
            });
            // Neither the control handle nor the inline accept owner escapes
            // before current combined Network controls have been applied.
            network.register(state.clone());
            deliver(
                result,
                Ok(ManagedHttpServer {
                    state: state.clone(),
                }),
            );
            let _ = network.events.send(NetworkEvent::ListenerStarted(address));
            // Deliberately no select/timeout: ServerRun owns its association
            // registry, paired drivers, whole HostHandles and incomplete cleanup.
            // Bounded Network shutdown waits elsewhere and retains this job.
            let status = run.await;
            // Keep the registered Controlled owner alive even when every public
            // handle/result is dropped; Network stop must still reach ServerRun.
            drop(state);
            record_http_completion(&network, status);
            let _ = network.events.send(NetworkEvent::ListenerStopped(address));
        })?;
        Ok(operation)
    }
}

#[cfg(feature = "http")]
fn record_http_completion(network: &Shared, status: http::ServerStatus) {
    let failures = usize::try_from(status.failed_tasks)
        .unwrap_or(usize::MAX)
        .saturating_add(usize::from(!status.stopped));
    if failures != 0 {
        let mut state = lock(&network.state);
        state.report.failed_supervisors = state.report.failed_supervisors.saturating_add(failures);
        let _ = network.events.send(NetworkEvent::SupervisorFailed);
    }
}

#[cfg(feature = "http")]
#[derive(Default)]
struct HttpControls {
    network: Controls,
    paused: bool,
    offline: bool,
    stopped: bool,
}

#[cfg(feature = "http")]
struct HttpState {
    handle: http::ServerHandle,
    controls: Mutex<HttpControls>,
}

#[cfg(feature = "http")]
impl HttpState {
    fn update(&self, update: impl FnOnce(&mut HttpControls)) {
        let mut controls = lock(&self.controls);
        update(&mut controls);
        self.handle.apply_controls(
            controls.network.paused || controls.paused,
            !controls.network.offline && !controls.offline,
            controls.network.stopped || controls.stopped,
        );
    }
}

#[cfg(feature = "http")]
impl Controlled for HttpState {
    fn apply(&self, controls: Controls) {
        self.update(|current| current.network = controls);
    }
}

/// Cloneable control/status handle for a managed candidate HTTP/HTTPS listener.
/// The Network retains ServerRun; hosts() snapshots never transfer pump ownership.
/// Local resume/online cannot override the parent Network's admission controls.
#[cfg(feature = "http")]
#[derive(Clone)]
pub struct ManagedHttpServer {
    state: Arc<HttpState>,
}

#[cfg(feature = "http")]
impl ManagedHttpServer {
    pub fn local_addr(&self) -> SocketAddr {
        self.state.handle.local_addr()
    }
    pub fn status(&self) -> http::ServerStatus {
        self.state.handle.status()
    }
    pub fn hosts(&self) -> Vec<Arc<Host>> {
        self.state.handle.hosts()
    }
    pub fn pause(&self) {
        self.state.update(|c| c.paused = true);
    }
    pub fn resume(&self) {
        self.state.update(|c| c.paused = false);
    }
    pub fn network_available(&self, available: bool) {
        self.state.update(|c| c.offline = !available);
    }
    /// Stop only this listener. Terminal even if Network controls later change.
    pub fn stop(&self) {
        self.state.update(|c| c.stopped = true);
    }
}

async fn supervise(shared: Arc<Shared>, mut receiver: mpsc::Receiver<Job>) {
    let mut tasks = JoinSet::new();
    let mut controls = shared.changed.subscribe();
    loop {
        if controls.borrow_and_update().stopped {
            receiver.close();
        }
        tokio::select! {
            biased;
            result = tasks.join_next(), if !tasks.is_empty() => {
                let mut state = lock(&shared.state);
                state.report.pending_operations -= 1;
                if result.is_some_and(|r| r.is_err()) {
                    state.report.failed_supervisors += 1;
                    let _ = shared.events.send(NetworkEvent::SupervisorFailed);
                }
            }
            _ = controls.changed(), if !receiver.is_closed() => {},
            job = receiver.recv() => match job {
                Some(job) => { tasks.spawn(job); }
                None => break,
            }
        }
    }
    while let Some(result) = tasks.join_next().await {
        let mut state = lock(&shared.state);
        state.report.pending_operations -= 1;
        if result.is_err() {
            state.report.failed_supervisors += 1;
        }
    }
}

struct Retired {
    shared: Arc<Shared>,
    owner: thread::JoinHandle<()>,
}
static RETIRED: OnceLock<Mutex<Vec<Retired>>> = OnceLock::new();

/// Reports dropped runtime owners and reaps only finished OS threads. It never
/// blocks on a live worker, including when invoked from a library callback.
pub fn retired_networks() -> Vec<ShutdownReport> {
    let mut retired = lock(RETIRED.get_or_init(Default::default));
    let mut reports = Vec::with_capacity(retired.len());
    let mut index = 0;
    while index < retired.len() {
        reports.push(lock(&retired[index].shared.state).report);
        if retired[index].owner.is_finished() {
            let owner = retired.swap_remove(index);
            let _ = owner.owner.join();
        } else {
            index += 1;
        }
    }
    reports
}

impl Drop for Network {
    fn drop(&mut self) {
        self.stop();
        if let Some(owner) = self.owner.take() {
            lock(RETIRED.get_or_init(Default::default)).push(Retired {
                shared: self.shared.clone(),
                owner,
            });
        }
    }
}

struct ClientState {
    client: Mutex<Option<Arc<ReconnectingClient>>>,
    status: Mutex<crate::client::StatusReceiver>,
}
impl Controlled for ClientState {
    fn apply(&self, controls: Controls) {
        if let Some(client) = lock(&self.client).as_ref() {
            if controls.stopped {
                client.stop();
            } else if controls.revision != 0 || controls.paused || controls.offline {
                client.apply_network_controls(controls.paused, !controls.offline);
            }
        }
    }
}

#[derive(Clone)]
pub struct ManagedClient {
    state: Arc<ClientState>,
    network: Arc<Shared>,
}
impl ManagedClient {
    pub(crate) fn active(&self) -> Result<Arc<ReconnectingClient>, CallError> {
        lock(&self.state.client)
            .clone()
            .ok_or(CallError::Unavailable { generation: None })
    }
    pub fn status(&self) -> LifecycleStatus {
        lock(&self.state.status).snapshot()
    }

    #[cfg(feature = "media")]
    pub(crate) fn operation<T: Send + 'static>(
        &self,
        job: impl Future<Output = T> + Send + 'static,
    ) -> Result<Operation<T>, Error> {
        let (op, sender) = result_pair();
        self.network
            .submit(async move { deliver(sender, job.await) })?;
        Ok(op)
    }
    pub fn subscribe_status(&self) -> crate::client::StatusReceiver {
        lock(&self.state.status).clone()
    }
    pub fn pause(&self) {
        if let Ok(c) = self.active() {
            c.pause();
        }
    }
    pub fn resume(&self) {
        let state = lock(&self.network.state);
        if !state.controls.paused && !state.controls.offline && !state.controls.stopped {
            if let Ok(c) = self.active() {
                c.resume();
            }
        }
    }
    pub fn retry(&self) {
        let state = lock(&self.network.state);
        if !state.controls.paused && !state.controls.offline && !state.controls.stopped {
            if let Ok(c) = self.active() {
                c.retry();
            }
        }
    }
    pub fn stop(&self) {
        if let Ok(c) = self.active() {
            c.stop();
        }
    }
    pub fn platform_wake(&self) {
        if let Ok(c) = self.active() {
            c.platform_wake();
        }
    }
    pub fn is_generation_current(&self, generation: u64) -> bool {
        self.active()
            .is_ok_and(|c| c.is_generation_current(generation))
    }

    /// Snapshot at submission, not when a pool worker eventually polls the call.
    /// Only the original generation may admit/deliver this RPC. Never retry it.
    pub fn call(
        &self,
        method: String,
        payload: Vec<u8>,
        timeout_ms: u32,
    ) -> Result<CallOperation, Error> {
        self.call_with_credit(method, payload, CallTimeout::Millis(timeout_ms), None)
    }

    pub(crate) fn call_with_credit(
        &self,
        method: String,
        payload: Vec<u8>,
        timeout: CallTimeout,
        credit: Option<ResultCredit>,
    ) -> Result<CallOperation, Error> {
        let active = self.active();
        let generation = active.as_ref().ok().and_then(|c| match c.status() {
            LifecycleStatus::CoreReady(r) | LifecycleStatus::RecoveryNegotiated(r) => {
                Some(r.generation)
            }
            _ => None,
        });
        let (operation, result) = result_pair();
        let bounded = credit.is_some();
        lock(&operation.0.value).credit = credit;
        timeout.millis().map_err(|_| Error::Timeout)?;
        self.network.submit(async move {
            let value = match (active, generation) {
                (Ok(client), Some(generation)) => {
                    // Construct the underlying synchronous snapshot FIRST, then
                    // verify our submission generation. Controls on another thread
                    // cannot slip a successor between this check and the snapshot.
                    let call =
                        client.call_timed(&method, payload, move || timeout.dispatch_millis());
                    if client.is_generation_current(generation) {
                        call.await.map(|mut response| {
                            if bounded && response.value.capacity() > response.value.len() {
                                response.value = response.value.into_boxed_slice().into_vec();
                            }
                            response
                        })
                    } else {
                        Err(CallError::Unavailable {
                            generation: Some(generation),
                        })
                    }
                }
                _ => Err(CallError::Unavailable { generation }),
            };
            deliver(result, value);
        })?;
        Ok(operation)
    }
}

/// Explicit TCP routes share one provisioned trust input factory. Addresses are
/// selected round-robin per dial attempt, never within an RPC. Authentication and
/// protocol errors remain terminal under ReconnectingClient's policy. There is no
/// discovered endpoint, downgrade, pin learning or implicit bootstrap fallback.
pub fn tcp_routes<F>(
    routes: Vec<SocketAddr>,
    allowlist: Vec<SocketAddr>,
    inputs: F,
    runtime: ConnectionConfig,
    limits: Limits,
) -> Result<impl Fn() -> DialFuture + Send + Sync, Error>
where
    F: Fn() -> Result<(ClientConfig, Vec<u8>), Error> + Send + Sync + 'static,
{
    limits.validate(&runtime)?;
    if routes.is_empty() || routes.len() > 256 || routes.iter().any(|r| !allowlist.contains(r)) {
        return Err(Error::Configuration);
    }
    let cursor = Mutex::new(0usize);
    Ok(move || {
        let address = {
            let mut index = lock(&cursor);
            let address = routes[*index];
            *index = (*index + 1) % routes.len();
            address
        };
        let inputs = inputs();
        let runtime = runtime.clone();
        let limits = limits.clone();
        Box::pin(async move {
            let (security, credential) = inputs?;
            tcp::connect(address, security, credential, runtime, limits).await
        }) as DialFuture
    })
}

/// Share across listeners for one aggregate handshake/live/teardown bound.
/// Each listener may additionally hold one locally admitted socket waiting for
/// this shared permit, without reading handshake bytes. Idle listeners do not
/// reserve shared capacity or starve a different listening endpoint.
pub struct Admission {
    maximum: usize,
    permits: Arc<Semaphore>,
    per_ip: Option<PeerAdmission>,
    attempts: Option<Arc<TcpAttemptLimiter>>,
    shared_tcp: Option<Arc<Semaphore>>,
}

#[path = "network_attempt_limit.rs"]
mod attempt_limit;
pub use attempt_limit::{TcpAttemptLimiter, TcpAttemptLimits, TcpFractionalAttemptLimits};

struct PeerAdmission {
    maximum: usize,
    peers: Mutex<BTreeMap<std::net::IpAddr, std::sync::Weak<()>>>,
}

impl Admission {
    pub fn new(maximum: usize) -> Result<Arc<Self>, Error> {
        Self::build(maximum, None, None, None)
    }

    /// Add a shared numeric peer cap to TCP listeners using this admission.
    /// A peer slot is checked before handshake reads and lasts until socket drop.
    pub fn with_tcp_peer_limit(maximum: usize, per_ip: usize) -> Result<Arc<Self>, Error> {
        Self::with_tcp_limits(maximum, per_ip, None)
    }

    /// Compose concurrency caps with an optional rate limiter, which may be
    /// shared with other TCP listeners independently of the concurrency caps.
    pub fn with_tcp_limits(
        maximum: usize,
        per_ip: usize,
        attempts: Option<Arc<TcpAttemptLimiter>>,
    ) -> Result<Arc<Self>, Error> {
        Self::tcp_limits(maximum, per_ip, attempts, None)
    }

    /// Retain the listener-local caps and add one socket pool across TCP listeners.
    /// A socket without shared credit is closed before reading a handshake.
    pub fn with_shared_tcp_limits(
        maximum: usize,
        per_ip: usize,
        attempts: Option<Arc<TcpAttemptLimiter>>,
        sockets: Arc<Semaphore>,
    ) -> Result<Arc<Self>, Error> {
        Self::tcp_limits(maximum, per_ip, attempts, Some(sockets))
    }

    fn tcp_limits(
        maximum: usize,
        per_ip: usize,
        attempts: Option<Arc<TcpAttemptLimiter>>,
        shared_tcp: Option<Arc<Semaphore>>,
    ) -> Result<Arc<Self>, Error> {
        if per_ip == 0 || per_ip > maximum {
            return Err(Error::Configuration);
        }
        Self::build(
            maximum,
            Some(PeerAdmission {
                maximum: per_ip,
                peers: Mutex::default(),
            }),
            attempts,
            shared_tcp,
        )
    }

    fn build(
        maximum: usize,
        per_ip: Option<PeerAdmission>,
        attempts: Option<Arc<TcpAttemptLimiter>>,
        shared_tcp: Option<Arc<Semaphore>>,
    ) -> Result<Arc<Self>, Error> {
        if maximum == 0 || maximum > Semaphore::MAX_PERMITS {
            return Err(Error::Configuration);
        }
        Ok(Arc::new(Self {
            maximum,
            permits: Arc::new(Semaphore::new(maximum)),
            per_ip,
            attempts,
            shared_tcp,
        }))
    }
    pub fn available(&self) -> usize {
        self.permits.available_permits()
    }
}

impl PeerAdmission {
    fn try_take(&self, ip: std::net::IpAddr) -> Option<Arc<()>> {
        // The shared global permit is already held. Dead keys are removed on
        // each accept; releasing a peer slot never needs to acquire the map.
        let mut peers = self.peers.try_lock().ok()?;
        peers.retain(|_, live| live.strong_count() != 0);
        let entry = peers.entry(ip.to_canonical()).or_default();
        if entry.strong_count() >= self.maximum {
            return None;
        }
        Some(entry.upgrade().unwrap_or_else(|| {
            let slot = Arc::new(());
            *entry = Arc::downgrade(&slot);
            slot
        }))
    }
}

/// Authority for one first-flight mode, including all factory-supplied services.
#[derive(Clone)]
pub struct TcpModePolicy {
    pub security: Arc<ServerConfig>,
    pub authenticator: Arc<dyn AuthenticatorFactory>,
    pub handler: Arc<dyn Handler>,
}

/// The clock and limits belong to the listener; authentication, handlers and
/// optional recovery belong to the selected mode alone.
pub struct TcpGatewayConfig {
    pub address: SocketAddr,
    pub admission: Arc<Admission>,
    pub bootstrap: TcpModePolicy,
    pub returning: TcpModePolicy,
    /// Trusted clock shared from socket admission through the live binding.
    /// Neither mode's factory selects time on behalf of the other.
    pub clock: syntra_runtime::elapsed::ElapsedClock,
    pub runtime: ConnectionConfig,
    pub limits: Limits,
}

/// Optional asynchronous authority for a managed TCP gateway. `begin` runs
/// after the provisioned binding matches, but before any client proof.
pub trait TcpGatewayProvider: Send + Sync {
    fn begin(
        &self,
        selector: &syntra_core::secure_channel::Context,
        connection: u64,
        peer_ip: std::net::IpAddr,
        stop: syntra_runtime::CancelToken,
        socket_closed: syntra_runtime::CancelToken,
    ) -> Result<Arc<dyn TcpGatewayBinding>, syntra_runtime::AuthError>;
}

/// One admitted socket, retained through its supervised teardown. A provider
/// whose operations can outlive their futures must retain it until they stop.
pub trait TcpGatewayBinding: Send + Sync {
    /// Observe the host with its installed TCP coordinator before Ready. A
    /// binding that needs owner-aware closure should retain only a weak reference.
    fn terminal_installed(&self, _host: &Arc<Host>) {}

    /// Optional socket-bound source, queried only once the protected hello was
    /// authorized and the listener mode explicitly configured a recovery service.
    fn recovery_source(
        self: Arc<Self>,
    ) -> Option<Arc<dyn syntra_runtime::recovery::wire::RecoverySource>> {
        None
    }

    fn lookup(
        self: Arc<Self>,
        budget: syntra_runtime::elapsed::ElapsedDeadline,
    ) -> std::pin::Pin<
        Box<
            dyn Future<
                    Output = Result<
                        syntra_core::secure_channel::Secret32,
                        syntra_runtime::AuthError,
                    >,
                > + Send,
        >,
    >;

    fn authorize(
        self: Arc<Self>,
        identity: &syntra_core::secure_channel::VerifiedIdentity,
        hello: zeroize::Zeroizing<Vec<u8>>,
        budget: syntra_runtime::elapsed::ElapsedDeadline,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<GatewayAuthorization, syntra_runtime::AuthError>> + Send>,
    >;
}

/// Connection-local policy, returned only after verified hello authorization.
pub struct GatewayAuthorization {
    pub principal: syntra_runtime::Principal,
    pub handler: Arc<dyn Handler>,
    pub authority: GatewayAuthority,
}

/// Exactly one source of connection validity. Terminal evidence must account
/// for every denial; an independent generic guard cannot be combined with it.
pub enum GatewayAuthority {
    Ordinary(Arc<dyn crate::ConnectionAuthorization>),
    /// Post-proof authorization whose only connection-wide revocation source is
    /// the one-way token. Cancel it on local withdrawal, including while idle.
    /// This does not replace external validity reads or per-RPC authorization.
    LocalRevocation(syntra_runtime::CancelToken),
    Terminal(
        syntra_runtime::terminal::MethodPolicy,
        syntra_runtime::terminal::ScopedMethods,
    ),
}

pub struct TcpServerConfig {
    pub address: SocketAddr,
    pub admission: Arc<Admission>,
    pub security: Arc<ServerConfig>,
    pub authenticator: Arc<dyn AuthenticatorFactory>,
    pub handler: Arc<dyn Handler>,
    pub runtime: ConnectionConfig,
    pub limits: Limits,
}

/// TLS is selected explicitly; WS is never a fallback for failed WSS policy.
#[cfg(feature = "websocket")]
#[derive(Clone)]
pub enum WebSocketTls {
    /// Native development/local I/O only, checked at bind and socket acceptance.
    Loopback,
    /// The provider must meet `tls::TlsProvider`'s real TLS/current-policy and
    /// cancellation contracts. Authority is provisioned, not learned from HTTP.
    Provider {
        provider: Arc<dyn tls::TlsProvider>,
        authority: tls::TlsAuthority,
    },
}

/// Managed WebSocket server configuration. `listen_ws` requires Loopback and a
/// WebSocket channel binding; `listen_wss` requires Provider and SecureWebSocket.
/// Admission can be shared with TCP and other WS/WSS listeners on this pool.
#[cfg(feature = "websocket")]
pub struct WebSocketServerConfig {
    pub address: SocketAddr,
    pub admission: Arc<Admission>,
    pub security: Arc<ServerConfig>,
    pub authenticator: Arc<dyn AuthenticatorFactory>,
    pub handler: Arc<dyn Handler>,
    pub runtime: ConnectionConfig,
    pub limits: Limits,
    pub tls: WebSocketTls,
}

#[derive(Clone)]
struct ServerSettings {
    admission: Arc<Admission>,
    security: Arc<ServerConfig>,
    authenticator: Arc<dyn AuthenticatorFactory>,
    handler: Arc<dyn Handler>,
    runtime: ConnectionConfig,
    limits: Limits,
}

/// Only carrier setup varies. Admission, controls, publication and whole-handle
/// cleanup below use one supervisor for every listener kind.
trait Acceptor: Send + Sync + 'static {
    type Stream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static;
    fn settings(&self) -> &ServerSettings;
    fn elapsed_clock(&self) -> syntra_runtime::elapsed::ElapsedClock {
        self.settings().authenticator.elapsed_clock()
    }
    fn local_addr(&self) -> Result<SocketAddr, Error>;
    fn accept_socket(
        &self,
    ) -> impl Future<Output = Result<Option<Self::Stream>, tcp::AcceptError>> + Send;
    fn admit_socket(&self, _stream: &mut Self::Stream) -> bool {
        true
    }
    fn shared_socket(&self, _stream: &mut Self::Stream) -> Option<Arc<OwnedSemaphorePermit>> {
        None
    }
    fn track_gateway_socket(
        &self,
        _stream: &mut Self::Stream,
        _state: &Arc<ServerState>,
        _id: u64,
        _scope: &GatewaySocket,
    ) -> Option<Arc<TrackedGatewaySocket>> {
        None
    }
    fn establish(
        &self,
        stream: Self::Stream,
        budget: EstablishmentBudget,
    ) -> impl Future<Output = Result<HostHandle, Error>> + Send + 'static;
}

struct TcpAcceptor {
    bootstrap: Option<(TcpModePolicy, syntra_runtime::elapsed::ElapsedClock)>,
    listener: tcp::Listener,
    settings: ServerSettings,
}
impl Acceptor for TcpAcceptor {
    type Stream = tcp::AdmittedStream;
    fn elapsed_clock(&self) -> syntra_runtime::elapsed::ElapsedClock {
        self.bootstrap.as_ref().map_or_else(
            || self.settings.authenticator.elapsed_clock(),
            |(_, clock)| clock.clone(),
        )
    }
    fn settings(&self) -> &ServerSettings {
        &self.settings
    }
    fn local_addr(&self) -> Result<SocketAddr, Error> {
        self.listener.local_addr()
    }
    async fn accept_socket(&self) -> Result<Option<Self::Stream>, tcp::AcceptError> {
        let stream = self.listener.accept_socket_classified().await?;
        if self
            .settings
            .admission
            .attempts
            .as_ref()
            .is_some_and(|limiter| !limiter.admit(stream.peer_addr.ip()))
        {
            return Ok(None);
        }
        Ok(Some(stream))
    }
    fn admit_socket(&self, stream: &mut Self::Stream) -> bool {
        let Some(peers) = &self.settings.admission.per_ip else {
            return true;
        };
        stream.peer_admission = peers.try_take(stream.peer_addr.ip());
        stream.peer_admission.is_some()
    }
    fn shared_socket(&self, stream: &mut Self::Stream) -> Option<Arc<OwnedSemaphorePermit>> {
        let pool = self.settings.admission.shared_tcp.as_ref()?;
        let permit = Arc::new(pool.clone().try_acquire_owned().ok()?);
        stream.shared_admission = Some(permit.clone());
        Some(permit)
    }
    fn track_gateway_socket(
        &self,
        stream: &mut Self::Stream,
        state: &Arc<ServerState>,
        id: u64,
        scope: &GatewaySocket,
    ) -> Option<Arc<TrackedGatewaySocket>> {
        self.bootstrap.as_ref()?;
        self.settings.authenticator.tcp_gateway_provider()?;
        let signals = Arc::new(GatewaySocketSignals {
            stop: scope.stop.clone(),
            done: Default::default(),
            io: Mutex::new(()),
        });
        lock(&state.gateway_sockets).insert(id, signals.clone());
        let tracker = Arc::new(TrackedGatewaySocket {
            state: state.clone(),
            id,
            signals,
        });
        stream.tracked = Some(tracker.clone());
        Some(tracker)
    }
    fn establish(
        &self,
        stream: Self::Stream,
        mut budget: EstablishmentBudget,
    ) -> impl Future<Output = Result<HostHandle, Error>> + Send + 'static {
        let settings = self.settings.clone();
        let bootstrap = self.bootstrap.clone();
        if let Some(route) = &mut budget.ready_route {
            route.peer_ip = Some(stream.peer_addr.ip().to_canonical());
            route.socket_closed = Some(stream.done.0.clone());
        }
        async move {
            tcp::accept_stream_policies(
                stream,
                (&settings.security, settings.authenticator, settings.handler),
                bootstrap.as_ref().map(|(p, _)| {
                    (
                        p.security.as_ref(),
                        p.authenticator.clone(),
                        p.handler.clone(),
                    )
                }),
                (settings.runtime.clone(), settings.limits.clone()),
                budget,
            )
            .await
        }
    }
}

#[cfg(feature = "websocket")]
struct WebSocketAcceptor {
    socket: tokio::net::TcpListener,
    local_admission: Arc<Semaphore>,
    tls: WebSocketTls,
    settings: ServerSettings,
}
#[cfg(feature = "websocket")]
impl Acceptor for WebSocketAcceptor {
    type Stream = WebSocketSocket;
    fn settings(&self) -> &ServerSettings {
        &self.settings
    }
    fn local_addr(&self) -> Result<SocketAddr, Error> {
        Ok(self.socket.local_addr()?)
    }
    async fn accept_socket(&self) -> Result<Option<Self::Stream>, tcp::AcceptError> {
        self.accept_socket_with(
            self.socket.accept(),
            || self.local_addr(),
            |socket| socket.set_nodelay(true),
        )
        .await
    }
    fn establish(
        &self,
        stream: Self::Stream,
        budget: EstablishmentBudget,
    ) -> impl Future<Output = Result<HostHandle, Error>> + Send + 'static {
        let settings = self.settings.clone();
        let tls = self.tls.clone();
        async move {
            match &tls {
                WebSocketTls::Loopback => {
                    websocket::accept_stream_with_budget(
                        stream,
                        &settings.security,
                        settings.authenticator.clone(),
                        settings.handler.clone(),
                        (settings.runtime.clone(), settings.limits.clone()),
                        budget,
                    )
                    .await
                }
                WebSocketTls::Provider {
                    provider,
                    authority,
                } => {
                    let stream = tls::accept_stream_with_budget(
                        stream,
                        provider.as_ref(),
                        authority.clone(),
                        budget,
                    )
                    .await?;
                    websocket::accept_verified_tls_stream(
                        stream,
                        authority,
                        &settings.security,
                        settings.authenticator.clone(),
                        settings.handler.clone(),
                        (settings.runtime.clone(), settings.limits.clone()),
                    )
                    .await
                }
            }
        }
    }
}

#[cfg(feature = "websocket")]
impl WebSocketAcceptor {
    async fn accept_socket_with(
        &self,
        raw_socket: impl Future<Output = std::io::Result<(tokio::net::TcpStream, SocketAddr)>> + Send,
        binding: impl FnOnce() -> Result<SocketAddr, Error> + Send,
        configure: impl FnOnce(&tokio::net::TcpStream) -> std::io::Result<()> + Send,
    ) -> Result<Option<WebSocketSocket>, tcp::AcceptError> {
        let permit = self
            .local_admission
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::Closed)?;
        let (socket, peer) = raw_socket.await.map_err(tcp::AcceptError::socket_accept)?;
        if matches!(self.tls, WebSocketTls::Loopback) && !loopback_socket(binding()?, peer) {
            // Reject this socket without stopping the listening service.
            return Ok(None);
        }
        configure(&socket).map_err(tcp::AcceptError::Retryable)?;
        Ok(Some(WebSocketSocket {
            socket,
            _permit: permit,
        }))
    }
}

#[cfg(feature = "websocket")]
fn loopback_socket(binding: SocketAddr, peer: SocketAddr) -> bool {
    binding.ip().is_loopback() && peer.ip().is_loopback()
}

/// Local socket admission follows the stream through TLS, splitting and pump
/// teardown. The separate shared permit survives even runtime execution leases.
#[cfg(feature = "websocket")]
struct WebSocketSocket {
    socket: tokio::net::TcpStream,
    _permit: OwnedSemaphorePermit,
}
#[cfg(feature = "websocket")]
impl tokio::io::AsyncRead for WebSocketSocket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().socket).poll_read(cx, buf)
    }
}
#[cfg(feature = "websocket")]
impl tokio::io::AsyncWrite for WebSocketSocket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().socket).poll_write(cx, bytes)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().socket).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().socket).poll_shutdown(cx)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServerStatus {
    /// Locally accepted socket awaiting shared admission; at most one/listener.
    pub waiting_admission: usize,
    pub admitted: usize,
    pub ready: usize,
    pub completed: u64,
    pub rejected: u64,
    pub failed_tasks: u64,
    pub stopped: bool,
}
struct ServerState {
    controls: watch::Sender<Controls>,
    hosts: Mutex<BTreeMap<u64, RoutedHost>>,
    status: Mutex<ServerStatus>,
    next_socket: AtomicU64,
    gateway_sockets: Mutex<BTreeMap<u64, Arc<GatewaySocketSignals>>>,
    exit: ListenerExit,
}

/// Read-only observer of one managed TCP, WS, or WSS accept loop.
/// It does not retain the listener, its connections, or their runtime.
#[derive(Clone, Debug)]
pub struct ListenerExit {
    result: Arc<OnceLock<Result<(), Error>>>,
}

impl ListenerExit {
    fn new() -> Self {
        Self {
            result: Arc::default(),
        }
    }

    /// `None` while listening, `Ok` on normal stop, or the terminal error.
    /// A result means the listener is no longer accepting, not that work joined.
    pub fn result(&self) -> Option<&Result<(), Error>> {
        self.result.get()
    }
}

struct ListenerExitGuard(ListenerExit);

impl Drop for ListenerExitGuard {
    fn drop(&mut self) {
        // The accept future and socket have unwound before the outer guard.
        // Never replace a result already published by the loop.
        let _ = self.0.result.set(Err(Error::Runtime));
    }
}

struct GatewaySocketSignals {
    stop: syntra_runtime::CancelToken,
    done: syntra_runtime::CancelToken,
    io: Mutex<()>,
}

/// Both the stream and its supervisor retain this owner.
pub(crate) struct TrackedGatewaySocket {
    state: Arc<ServerState>,
    id: u64,
    signals: Arc<GatewaySocketSignals>,
}

impl TrackedGatewaySocket {
    pub(crate) fn poll_io<T>(
        &self,
        poll: impl FnOnce() -> Poll<std::io::Result<T>>,
    ) -> Poll<std::io::Result<T>> {
        let _io = lock(&self.signals.io);
        if self.signals.stop.is_cancelled() {
            return Poll::Ready(Err(std::io::ErrorKind::ConnectionAborted.into()));
        }
        poll()
    }
}

impl Drop for TrackedGatewaySocket {
    fn drop(&mut self) {
        let mut sockets = lock(&self.state.gateway_sockets);
        self.signals.done.cancel();
        sockets.remove(&self.id);
    }
}

struct RoutedHost {
    host: Arc<Host>,
    published: bool,
}

/// One route slot per admitted socket, removed by ConnectionOwner on every exit.
#[derive(Clone)]
pub(crate) struct ReadyRoute {
    state: Arc<ServerState>,
    id: u64,
    revision: u64,
    pub(crate) scope: Arc<GatewaySocket>,
    pub(crate) peer_ip: Option<std::net::IpAddr>,
    pub(crate) socket_closed: Option<syntra_runtime::CancelToken>,
}

#[derive(Default)]
pub(crate) struct GatewaySocket {
    pub(crate) stop: syntra_runtime::CancelToken,
    pub(crate) binding: Mutex<Option<Arc<dyn TcpGatewayBinding>>>,
}

impl ReadyRoute {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }
    pub(crate) fn reserve(self, host: Arc<Host>) -> Result<(), Error> {
        let controls = self.state.controls.borrow();
        if controls.revision != self.revision || controls.stopped {
            return Err(Error::Closed);
        }
        let mut hosts = lock(&self.state.hosts);
        let std::collections::btree_map::Entry::Vacant(entry) = hosts.entry(self.id) else {
            return Err(Error::Configuration);
        };
        entry.insert(RoutedHost {
            host,
            published: false,
        });
        Ok(())
    }
}

impl ServerState {
    // Promote the existing claim; never publish a different or unregistered host.
    fn publish(&self, id: u64, host: &Arc<Host>) -> bool {
        let mut routes = lock(&self.hosts);
        let Some(route) = routes
            .get_mut(&id)
            .filter(|r| !r.published && Arc::ptr_eq(&r.host, host))
        else {
            return false;
        };
        route.published = true;
        lock(&self.status).ready += 1;
        true
    }
}
impl Controlled for ServerState {
    fn apply(&self, controls: Controls) {
        // Publish before taking hosts: publication takes a watch write lock,
        // whereas ready publication holds its read lock before taking hosts.
        self.controls.send_modify(|current| {
            let stopped = current.stopped || controls.stopped;
            *current = controls;
            current.stopped = stopped;
        });
        // Suspend synchronously before returning controls to the application.
        if controls.revision != 0 || controls.stopped || controls.paused || controls.offline {
            for host in lock(&self.hosts).values() {
                host.host.suspend();
            }
        }
    }
}
#[derive(Clone)]
pub struct ManagedServer {
    state: Arc<ServerState>,
    address: SocketAddr,
}
impl ManagedServer {
    /// Atomically select and abort tracked TCP gateway sockets, including those
    /// accepted but not yet admitted or parsed. Each returned token is signalled
    /// after its stream and native supervisor leave, not after foreign work.
    /// The selector runs under the registry lock; it must not block or reenter.
    #[doc(hidden)]
    pub fn fence_gateway_sockets(
        &self,
        mut select: impl FnMut(u64) -> bool,
    ) -> Vec<syntra_runtime::CancelToken> {
        let sockets = lock(&self.state.gateway_sockets);
        sockets
            .iter()
            .filter_map(|(&id, socket)| {
                if !select(id) {
                    return None;
                }
                let _io = lock(&socket.io);
                socket.stop.cancel();
                Some(socket.done.clone())
            })
            .collect()
    }
    /// Enqueue on one published listener-local socket, never a successor.
    /// The subject guard must match that socket's bound principal.
    pub fn try_notify_connection(
        &self,
        connection: u64,
        subject: &str,
        payload: Vec<u8>,
    ) -> Result<(), Error> {
        let hosts = self.state.hosts.try_lock().map_err(|_| Error::Runtime)?;
        let host = hosts
            .get(&connection)
            .filter(|h| h.published)
            .ok_or(Error::Closed)?;
        let target = host
            .host
            .try_notification_target(subject)
            .map_err(|e| Error::LocalProtocol(e.code()))?
            .ok_or(Error::Authentication)?;
        target
            .try_send(payload)
            .map_err(|e| Error::LocalProtocol(e.code()))
    }
    /// Queue a notification only for a unique live session bound to `subject`.
    /// A matching binding writing Ready also prevents delivery until publication
    /// or retirement. Success means local enqueue, not peer receipt.
    pub fn try_notify_subject(&self, subject: &str, payload: Vec<u8>) -> Result<(), Error> {
        let hosts = self.state.hosts.try_lock().map_err(|_| Error::Runtime)?;
        let mut target = None;
        for host in hosts.values() {
            if let Some(candidate) = host
                .host
                .try_notification_target(subject)
                .map_err(|e| Error::LocalProtocol(e.code()))?
            {
                if !host.published || target.is_some() {
                    return Err(Error::Authentication);
                }
                target = Some(candidate);
            }
        }
        let target = target.ok_or(Error::Authentication)?;
        target
            .try_send(payload)
            .map_err(|e| Error::LocalProtocol(e.code()))
    }
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }
    pub fn status(&self) -> ServerStatus {
        *lock(&self.state.status)
    }
    /// Observe this listener's exit independently of connection teardown.
    pub fn listener_exit(&self) -> ListenerExit {
        self.state.exit.clone()
    }
    pub fn stop(&self) {
        let mut controls = *self.state.controls.borrow();
        controls.stopped = true;
        self.state.apply(controls);
    }
}

struct Accepted<S> {
    id: u64,
    scope: Arc<GatewaySocket>,
    permit: OwnedSemaphorePermit,
    shared: Option<Arc<OwnedSemaphorePermit>>,
    stream: S,
    budget: EstablishmentBudget,
    tracked: Option<Arc<TrackedGatewaySocket>>,
}

async fn accept_admitted<A: Acceptor>(
    acceptor: &A,
    state: Arc<ServerState>,
) -> Result<Option<Accepted<A::Stream>>, tcp::AcceptError> {
    let Some(mut stream) = acceptor.accept_socket().await? else {
        return Ok(None);
    };
    let settings = acceptor.settings();
    // Start at socket acceptance, not after tracking, queueing, TLS or upgrade.
    let budget =
        match EstablishmentBudget::new(acceptor.elapsed_clock(), settings.limits.attempt_timeout) {
            Ok(budget) => budget,
            Err(_) => return Ok(None),
        };
    let id = state
        .next_socket
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| tcp::AcceptError::Terminal(Error::Configuration))?
        + 1;
    let scope = Arc::new(GatewaySocket::default());
    let tracked = acceptor.track_gateway_socket(&mut stream, &state, id, &scope);
    lock(&state.status).waiting_admission += 1;
    let _waiting = WaitingAdmission(state);
    let permit = if settings.admission.shared_tcp.is_some() {
        match settings.admission.permits.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => return Ok(None),
        }
    } else {
        match tokio::select! {
            biased;
            _ = scope.stop.cancelled() => return Ok(None),
            admitted = budget.run(settings.admission.permits.clone().acquire_owned()) => admitted,
        } {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => return Err(Error::Closed.into()),
            Err(_) => return Ok(None),
        }
    };
    let shared = acceptor.shared_socket(&mut stream);
    if settings.admission.shared_tcp.is_some() && shared.is_none() {
        return Ok(None);
    }
    if !acceptor.admit_socket(&mut stream) {
        return Ok(None);
    }
    Ok(Some(Accepted {
        id,
        scope,
        permit,
        shared,
        stream,
        budget,
        tracked,
    }))
}

async fn serve<A: Acceptor>(
    acceptor: A,
    state: Arc<ServerState>,
    network: Arc<Shared>,
    address: SocketAddr,
) {
    let mut controls = state.controls.subscribe();
    let mut tasks = JoinSet::new();
    let mut retry_not_before = None;
    // The pending accept owns its socket and shared-admission queue position.
    // Joining a different connection must not cancel either. Only a lifecycle
    // update or listener shutdown discards an unfinished admission.
    let mut accepting = Box::pin(accept_admitted(&acceptor, state.clone()));
    let mut accepting_revision = controls.borrow().revision;
    let exit = loop {
        let current = *controls.borrow_and_update();
        if current.stopped {
            break Ok(());
        }
        // A revision can arrive after a task-join branch wins but before this
        // snapshot; do not depend on selecting changed() to cancel admission.
        if current.revision != accepting_revision {
            accepting
                .as_mut()
                .set(accept_admitted(&acceptor, state.clone()));
            accepting_revision = current.revision;
        }
        tokio::select! {
            biased;
            _ = controls.changed() => {},
            result = tasks.join_next(), if !tasks.is_empty() => {
                if result.is_some_and(|r| r.is_err()) { lock(&state.status).failed_tasks += 1; }
            }
            _ = tokio::time::sleep_until(retry_not_before.unwrap_or_else(tokio::time::Instant::now)), if retry_not_before.is_some() => {
                retry_not_before = None;
            }
            accepted = &mut accepting, if !current.paused && !current.offline && retry_not_before.is_none() => {
                accepting.as_mut().set(accept_admitted(&acceptor, state.clone()));
                let Accepted { id, scope, permit, shared, stream, mut budget, tracked } = match accepted {
                    Ok(Some(accepted)) => accepted,
                    Ok(None) => {
                        lock(&state.status).rejected += 1;
                        let _ = network.events.send(NetworkEvent::ConnectionRejected(address));
                        continue;
                    }
                    Err(tcp::AcceptError::Retryable(error)) => {
                        // Reservations and any failed socket are already dropped.
                        // Keep controls and connection jobs live during the delay.
                        tracing::warn!(%error, "listener accept/setup failed; retrying");
                        retry_not_before = Some(tokio::time::Instant::now() + Duration::from_millis(100));
                        continue;
                    }
                    Err(tcp::AcceptError::Terminal(error)) => {
                        lock(&state.status).failed_tasks += 1;
                        break Err(error);
                    }
                };
                lock(&state.status).admitted += 1;
                let state = state.clone();
                budget.ready_route = Some(ReadyRoute { state: state.clone(), id, revision: current.revision, scope: scope.clone(), peer_ip: None, socket_closed: None });
                let establishment = acceptor.establish(stream, budget);
                let network = network.clone();
                tasks.spawn(async move {
                    let socket_tracking = tracked;
                    let _admission = ConnectionOwner { state: state.clone(), id, _permit: permit, _shared: shared };
                    let mut changed = state.controls.subscribe();
                    let mut host = tokio::select! {
                        biased;
                        _ = revised(&mut changed, current.revision) => return,
                        _ = scope.stop.cancelled() => return,
                        result = establishment => match result {
                            Ok(host) => host,
                            Err(_) => {
                                lock(&state.status).rejected += 1;
                                let _ = network.events.send(NetworkEvent::ConnectionRejected(address));
                                return;
                            }
                        }
                    };
                    // Publication is serialized with controls to avoid making a
                    // connection usable after a pause raced message readiness.
                    let published = {
                        let latest = state.controls.borrow();
                        if latest.revision == current.revision && !latest.stopped && !scope.stop.is_cancelled() && state.publish(id, &host.host) {
                            let _ = network.events.send(NetworkEvent::ConnectionReady(address));
                            true
                        } else { false }
                    };
                    if published {
                        let mut closed = host.host.subscribe_close();
                        tokio::select! {
                            biased;
                            _ = revised(&mut changed, current.revision) => {},
                            _ = scope.stop.cancelled() => {},
                            _ = async { while !*closed.borrow_and_update() { if closed.changed().await.is_err() { break; } } } => {},
                        }
                    }
                    let failures = retire_host(&mut host, network.grace).await;
                    lock(&state.status).failed_tasks += failures;
                    drop(host);
                    drop(_admission);
                    // Keep the selector binding available until native tracking retires.
                    drop(socket_tracking);
                    drop(scope);
                });
            }
        }
    };
    // Close listener first; all accepted owners remain in the JoinSet until joined.
    drop(accepting);
    drop(acceptor);
    let mut stopped = *state.controls.borrow();
    stopped.stopped = true;
    state.apply(stopped);
    // Report exit even if an admitted connection still owns foreign work.
    let _ = state.exit.result.set(exit);
    while let Some(result) = tasks.join_next().await {
        if result.is_err() {
            lock(&state.status).failed_tasks += 1;
        }
    }
    lock(&state.status).stopped = true;
    lock(&network.state).report.failed_supervisors += lock(&state.status).failed_tasks as usize;
    let _ = network.events.send(NetworkEvent::ListenerStopped(address));
}

async fn revised(receiver: &mut watch::Receiver<Controls>, revision: u64) {
    loop {
        let controls = *receiver.borrow_and_update();
        if controls.revision != revision || controls.stopped {
            return;
        }
        if receiver.changed().await.is_err() {
            return;
        }
    }
}

struct ConnectionOwner {
    state: Arc<ServerState>,
    id: u64,
    _permit: OwnedSemaphorePermit,
    _shared: Option<Arc<OwnedSemaphorePermit>>,
}

struct WaitingAdmission(Arc<ServerState>);
impl Drop for WaitingAdmission {
    fn drop(&mut self) {
        lock(&self.0.status).waiting_admission -= 1;
    }
}
impl Drop for ConnectionOwner {
    fn drop(&mut self) {
        let ready = lock(&self.state.hosts)
            .remove(&self.id)
            .is_some_and(|r| r.published);
        let mut status = lock(&self.state.status);
        status.admitted -= 1;
        status.ready -= usize::from(ready);
        status.completed = status.completed.saturating_add(1);
    }
}

async fn retire_host(host: &mut HostHandle, grace: Duration) -> u64 {
    host.suspend();
    // The first pump/runtime shutdown deadline remains authoritative. Polling an
    // incomplete owner again observes completion; it never refreshes that budget.
    loop {
        let transport = host.shutdown_transport(grace).await;
        let report = host.host.shutdown_report();
        if matches!(transport, Ok(TransportShutdown::Complete))
            && report.phase == ShutdownPhase::Complete
        {
            return report.failed_tasks as u64;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use std::{
        collections::VecDeque,
        sync::atomic::{AtomicUsize, Ordering},
    };

    #[cfg(feature = "media")]
    #[tokio::test(start_paused = true)]
    async fn dispatch_timeout_distinguishes_expiry_from_clock_discontinuity() {
        use syntra_core::SyntraError;
        use syntra_runtime::elapsed::ElapsedClock;

        let clock = ElapsedClock::lifecycle_driven();
        let timeout = CallTimeout::Until(clock.deadline_after(Duration::from_secs(1)).unwrap());
        assert_eq!(timeout.millis(), Ok(1000));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(matches!(
            timeout.dispatch_millis(),
            Err(SyntraError::DeadlineExceeded(message)) if message == "expired before dispatch"
        ));

        let timeout = CallTimeout::Until(clock.deadline_after(Duration::from_secs(1)).unwrap());
        assert_eq!(timeout.millis(), Ok(1000));
        clock.invalidate();
        assert!(matches!(
            timeout.dispatch_millis(),
            Err(SyntraError::DeadlineExceeded(message))
                if message == "elapsed clock continuity lost before dispatch"
        ));
    }

    fn accept_settings() -> ServerSettings {
        use syntra_core::secure_channel::{generate_server_key, Mode, VerifiedIdentity};
        use syntra_runtime::{AllowAnonymous, AuthError, Authenticator, FnHandler, HandlerOutcome};
        let (private_key, _) = generate_server_key().unwrap();
        ServerSettings {
            admission: Admission::new(2).unwrap(),
            security: Arc::new(ServerConfig {
                mode: Mode::Bootstrap,
                carrier: Carrier::Tcp,
                server_key_id: 1,
                scope: b"accept-retry".to_vec(),
                private_key,
                store: None,
            }),
            authenticator: Arc::new(
                |_: &VerifiedIdentity| -> Result<Arc<dyn Authenticator>, AuthError> {
                    Ok(Arc::new(AllowAnonymous))
                },
            ),
            handler: Arc::new(FnHandler(|_, bytes, _| async {
                HandlerOutcome::Payload(bytes)
            })),
            runtime: ConnectionConfig::default(),
            limits: Limits::default(),
        }
    }

    fn accept_state() -> (Arc<ServerState>, Arc<Shared>) {
        let (controls, _) = watch::channel(Controls::default());
        let state = Arc::new(ServerState {
            controls,
            hosts: Mutex::new(BTreeMap::new()),
            status: Mutex::new(ServerStatus::default()),
            next_socket: AtomicU64::new(0),
            gateway_sockets: Mutex::default(),
            exit: ListenerExit::new(),
        });
        let (changed, _) = watch::channel(Controls::default());
        let (events, _) = broadcast::channel(16);
        let (jobs, _) = mpsc::channel(1);
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                controls: Controls::default(),
                services: Vec::new(),
                report: ShutdownReport::default(),
                latest_listener_exit: None,
            }),
            completed: Condvar::new(),
            changed,
            jobs,
            admission: Arc::new(Semaphore::new(1)),
            events,
            grace: Duration::from_secs(1),
        });
        (state, shared)
    }

    struct RetryAcceptor {
        settings: ServerSettings,
        calls: Arc<AtomicUsize>,
        outcomes: Mutex<VecDeque<Result<Option<tokio::io::DuplexStream>, tcp::AcceptError>>>,
    }
    impl Acceptor for RetryAcceptor {
        type Stream = tokio::io::DuplexStream;
        fn settings(&self) -> &ServerSettings {
            &self.settings
        }
        fn local_addr(&self) -> Result<SocketAddr, Error> {
            Ok("127.0.0.1:1".parse().unwrap())
        }
        async fn accept_socket(&self) -> Result<Option<Self::Stream>, tcp::AcceptError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let next = lock(&self.outcomes).pop_front();
            match next {
                Some(next) => next,
                None => std::future::pending().await,
            }
        }
        // An async method would borrow self, but the acceptor requires a 'static future.
        #[allow(clippy::manual_async_fn)]
        fn establish(
            &self,
            mut stream: Self::Stream,
            _: EstablishmentBudget,
        ) -> impl Future<Output = Result<HostHandle, Error>> + Send + 'static {
            async move {
                use tokio::io::AsyncReadExt;
                stream.read_u8().await?;
                Err(Error::Framing)
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn managed_accept_retries_after_100ms_without_spinning() {
        let (state, shared) = accept_state();
        let calls = Arc::new(AtomicUsize::new(0));
        let (stream, _peer) = tokio::io::duplex(16);
        let acceptor = RetryAcceptor {
            settings: accept_settings(),
            calls: calls.clone(),
            outcomes: Mutex::new(VecDeque::from([
                Err(tcp::AcceptError::socket_accept(
                    std::io::ErrorKind::ConnectionAborted.into(),
                )),
                Ok(Some(stream)),
            ])),
        };
        let mut run = Box::pin(serve(
            acceptor,
            state.clone(),
            shared,
            "127.0.0.1:1".parse().unwrap(),
        ));
        assert!(
            run.as_mut().now_or_never().is_none(),
            "transient accept must not stop listener"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(state.exit.result().is_none());
        tokio::time::advance(Duration::from_millis(99)).await;
        assert!(run.as_mut().now_or_never().is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(run.as_mut().now_or_never().is_none());
        assert_eq!(lock(&state.status).admitted, 1);
        state.apply(Controls {
            stopped: true,
            ..Default::default()
        });
        run.await;
        assert!(matches!(state.exit.result(), Some(Ok(()))));
        assert!(lock(&state.status).stopped);
        assert_eq!(lock(&state.status).failed_tasks, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn managed_accept_terminal_errors_stop_once_without_retry() {
        use std::io::ErrorKind;
        let io = |kind: ErrorKind| tcp::AcceptError::socket_accept(kind.into());
        for (error, kind) in [
            (Error::Closed.into(), None),
            (Error::Configuration.into(), None),
            // The same kind is retryable only at the raw accept boundary.
            (
                Error::Io(ErrorKind::ConnectionAborted.into()).into(),
                Some(ErrorKind::ConnectionAborted),
            ),
            (
                io(ErrorKind::PermissionDenied),
                Some(ErrorKind::PermissionDenied),
            ),
            (io(ErrorKind::InvalidInput), Some(ErrorKind::InvalidInput)),
            (io(ErrorKind::Other), Some(ErrorKind::Other)),
        ] {
            let expected = match &error {
                tcp::AcceptError::Terminal(error) => std::mem::discriminant(error),
                _ => panic!("fixture must be terminal"),
            };
            let (state, shared) = accept_state();
            let mut events = shared.events.subscribe();
            let calls = Arc::new(AtomicUsize::new(0));
            let acceptor = RetryAcceptor {
                settings: accept_settings(),
                calls: calls.clone(),
                outcomes: Mutex::new(VecDeque::from([Err(error), Ok(None)])),
            };
            let now = tokio::time::Instant::now();
            serve(
                acceptor,
                state.clone(),
                shared.clone(),
                "127.0.0.1:1".parse().unwrap(),
            )
            .now_or_never()
            .expect("terminal failure must finish immediately");
            assert_eq!(tokio::time::Instant::now(), now);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            state.apply(Controls {
                stopped: true,
                ..Default::default()
            });
            let Some(Err(error)) = state.exit.result() else {
                panic!("lost terminal error");
            };
            assert_eq!(std::mem::discriminant(error), expected);
            if let Some(kind) = kind {
                assert!(matches!(error, Error::Io(error) if error.kind() == kind));
            }
            assert!(lock(&state.status).stopped);
            assert_eq!(lock(&state.status).failed_tasks, 1);
            assert_eq!(lock(&shared.state).report.failed_supervisors, 1);
            assert!(matches!(
                events.try_recv().unwrap(),
                NetworkEvent::ListenerStopped(_)
            ));
            assert!(events.try_recv().is_err());
        }
    }

    #[derive(Default)]
    struct SocketFaults {
        sockets: Mutex<VecDeque<std::io::Result<(tokio::net::TcpStream, SocketAddr)>>>,
        calls: AtomicUsize,
        fail_setup: std::sync::atomic::AtomicBool,
    }
    impl SocketFaults {
        async fn accept(&self) -> std::io::Result<(tokio::net::TcpStream, SocketAddr)> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let next = lock(&self.sockets).pop_front();
            match next {
                Some(next) => next,
                None => std::future::pending().await,
            }
        }
        fn configure(&self, socket: &tokio::net::TcpStream) -> std::io::Result<()> {
            if self.fail_setup.swap(false, Ordering::SeqCst) {
                Err(std::io::ErrorKind::Other.into())
            } else {
                socket.set_nodelay(true)
            }
        }
    }
    trait InjectAccept: Acceptor {
        fn injected(
            &self,
            faults: &SocketFaults,
        ) -> impl Future<Output = Result<Option<Self::Stream>, tcp::AcceptError>> + Send;
    }
    impl InjectAccept for TcpAcceptor {
        async fn injected(
            &self,
            faults: &SocketFaults,
        ) -> Result<Option<Self::Stream>, tcp::AcceptError> {
            self.listener
                .accept_socket_with(faults.accept(), |socket| faults.configure(socket))
                .await
                .map(Some)
        }
    }
    #[cfg(feature = "websocket")]
    impl InjectAccept for WebSocketAcceptor {
        async fn injected(
            &self,
            faults: &SocketFaults,
        ) -> Result<Option<Self::Stream>, tcp::AcceptError> {
            self.accept_socket_with(
                faults.accept(),
                || self.local_addr(),
                |socket| faults.configure(socket),
            )
            .await
        }
    }
    struct InjectedAcceptor<A> {
        inner: A,
        faults: Arc<SocketFaults>,
    }
    impl<A: InjectAccept> Acceptor for InjectedAcceptor<A> {
        type Stream = A::Stream;
        fn settings(&self) -> &ServerSettings {
            self.inner.settings()
        }
        fn local_addr(&self) -> Result<SocketAddr, Error> {
            self.inner.local_addr()
        }
        async fn accept_socket(&self) -> Result<Option<Self::Stream>, tcp::AcceptError> {
            self.inner.injected(&self.faults).await
        }
        fn establish(
            &self,
            stream: Self::Stream,
            budget: EstablishmentBudget,
        ) -> impl Future<Output = Result<HostHandle, Error>> + Send + 'static {
            self.inner.establish(stream, budget)
        }
    }
    async fn accepted_pair() -> (tokio::net::TcpStream, (tokio::net::TcpStream, SocketAddr)) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        (peer, listener.accept().await.unwrap())
    }
    fn resource_error() -> std::io::Error {
        #[cfg(unix)]
        {
            std::io::Error::from_raw_os_error(24)
        }
        #[cfg(windows)]
        {
            std::io::Error::from_raw_os_error(10024)
        }
        #[cfg(not(any(unix, windows)))]
        {
            std::io::ErrorKind::OutOfMemory.into()
        }
    }
    fn poll_listener(run: Pin<&mut impl Future<Output = ()>>) {
        assert!(
            run.now_or_never().is_none(),
            "listener stopped unexpectedly"
        );
    }
    fn assert_socket_released(status: &ServerState, admission: &Admission) {
        assert_eq!(admission.available(), admission.maximum);
        let status = lock(&status.status);
        assert_eq!(status.waiting_admission, 0);
        assert_eq!(status.admitted, 0);
        assert_eq!(status.failed_tasks, 0);
        assert!(!status.stopped);
    }

    async fn socket_setup_retry_controls_and_child<A: InjectAccept>(inner: A) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut rejected_peer, rejected) = accepted_pair().await;
        let (mut peer, accepted) = accepted_pair().await;
        let faults = Arc::new(SocketFaults::default());
        faults.fail_setup.store(true, Ordering::SeqCst);
        lock(&faults.sockets).extend([
            Ok(rejected),
            Err(std::io::ErrorKind::ConnectionAborted.into()),
            Err(resource_error()),
            Ok(accepted),
            Err(resource_error()),
        ]);
        let admission = inner.settings().admission.clone();
        let address = inner.local_addr().unwrap();
        let (state, shared) = accept_state();
        let acceptor = InjectedAcceptor {
            inner,
            faults: faults.clone(),
        };
        let mut run = Box::pin(serve(acceptor, state.clone(), shared.clone(), address));
        poll_listener(run.as_mut());
        assert_socket_released(&state, &admission);
        // Waiting for real socket EOF must not spend the initial retry delay.
        assert_eq!(
            without_advancing_time(rejected_peer.read_u8())
                .await
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        assert_eq!(faults.calls.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_millis(99)).await;
        poll_listener(run.as_mut());
        state.apply(Controls {
            revision: 1,
            paused: true,
            ..Default::default()
        });
        poll_listener(run.as_mut());
        state.apply(Controls {
            revision: 2,
            offline: true,
            ..Default::default()
        });
        poll_listener(run.as_mut());
        state.apply(Controls {
            revision: 3,
            ..Default::default()
        });
        poll_listener(run.as_mut());
        assert_eq!(
            faults.calls.load(Ordering::SeqCst),
            1,
            "controls must not erase backoff"
        );
        state.apply(Controls {
            revision: 4,
            paused: true,
            ..Default::default()
        });
        tokio::time::advance(Duration::from_millis(1)).await;
        poll_listener(run.as_mut());
        assert_eq!(
            faults.calls.load(Ordering::SeqCst),
            1,
            "pause must block accept after delay"
        );
        state.apply(Controls {
            revision: 5,
            offline: true,
            ..Default::default()
        });
        poll_listener(run.as_mut());
        assert_eq!(faults.calls.load(Ordering::SeqCst), 1);
        state.apply(Controls {
            revision: 6,
            ..Default::default()
        });
        poll_listener(run.as_mut());
        assert_eq!(faults.calls.load(Ordering::SeqCst), 2);
        assert_socket_released(&state, &admission);
        tokio::time::advance(Duration::from_millis(100)).await;
        poll_listener(run.as_mut());
        assert_eq!(faults.calls.load(Ordering::SeqCst), 3);
        assert_socket_released(&state, &admission);
        tokio::time::advance(Duration::from_millis(100)).await;
        poll_listener(run.as_mut());
        assert_eq!(faults.calls.load(Ordering::SeqCst), 5);
        assert_eq!(lock(&state.status).admitted, 1);
        let now = tokio::time::Instant::now();
        // Invalid setup bytes release the existing child while accept is delayed.
        without_advancing_time(async {
            peer.write_all(b"\0\0\r\n\r\n").await.unwrap();
            loop {
                tokio::task::yield_now().await;
                poll_listener(run.as_mut());
                if lock(&state.status).completed == 1 {
                    break;
                }
            }
        })
        .await;
        assert_eq!(
            lock(&state.status).completed,
            1,
            "child must progress during backoff"
        );
        assert_eq!(tokio::time::Instant::now(), now);
        assert_eq!(faults.calls.load(Ordering::SeqCst), 5);
        assert_socket_released(&state, &admission);
        state.apply(Controls {
            revision: 7,
            stopped: true,
            ..Default::default()
        });
        run.as_mut()
            .now_or_never()
            .expect("stop must interrupt backoff");
        assert_eq!(tokio::time::Instant::now(), now);
        assert!(lock(&state.status).stopped);
        assert_eq!(lock(&shared.state).report.failed_supervisors, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn shared_tcp_socket_credit_covers_incomplete_handshakes() {
        let sockets = Arc::new(Semaphore::new(1));
        let mut first = test_tcp_acceptor(2).await;
        let mut second = test_tcp_acceptor(2).await;
        for acceptor in [&mut first, &mut second] {
            acceptor.settings.admission =
                Admission::with_shared_tcp_limits(2, 2, None, sockets.clone()).unwrap();
        }
        let (state, _) = accept_state();
        let _idle = tokio::net::TcpStream::connect(first.local_addr().unwrap())
            .await
            .unwrap();
        let held = accept_admitted(&first, state.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sockets.available_permits(), 0);

        let mut rejected = tokio::net::TcpStream::connect(second.local_addr().unwrap())
            .await
            .unwrap();
        assert!(accept_admitted(&second, state.clone())
            .await
            .unwrap()
            .is_none());
        use tokio::io::AsyncReadExt;
        assert_eq!(rejected.read(&mut [0]).await.unwrap(), 0);

        let Accepted { stream, shared, .. } = held;
        drop(stream);
        assert_eq!(
            sockets.available_permits(),
            0,
            "teardown owner still holds credit"
        );
        drop(shared);
        let _next = tokio::net::TcpStream::connect(second.local_addr().unwrap())
            .await
            .unwrap();
        assert!(accept_admitted(&second, state).await.unwrap().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn tcp_attempt_limit_is_shared_before_handshake_and_independent_of_slots() {
        let limiter = TcpAttemptLimiter::with_clock(
            TcpAttemptLimits {
                global_per_second: 2,
                global_burst: 1,
                per_ip_per_second: 2,
                per_ip_burst: 1,
                max_tracked_ips: 8,
            },
            syntra_runtime::elapsed::ElapsedClock::lifecycle_driven(),
        )
        .unwrap();
        let mut first = test_tcp_acceptor(2).await;
        let mut second = test_tcp_acceptor(2).await;
        first.settings.admission = Admission::with_tcp_limits(2, 1, Some(limiter.clone())).unwrap();
        second.settings.admission = Admission::with_tcp_limits(2, 1, Some(limiter)).unwrap();

        let _idle = tokio::net::TcpStream::connect(first.local_addr().unwrap())
            .await
            .unwrap();
        let mut accepted = first.accept_socket().await.unwrap().unwrap();
        assert!(first.admit_socket(&mut accepted));
        let mut rejected = tokio::net::TcpStream::connect(second.local_addr().unwrap())
            .await
            .unwrap();
        assert!(second.accept_socket().await.unwrap().is_none());
        use tokio::io::AsyncReadExt;
        assert_eq!(rejected.read(&mut [0]).await.unwrap(), 0);

        tokio::time::advance(Duration::from_millis(500)).await;
        let _next = tokio::net::TcpStream::connect(first.local_addr().unwrap())
            .await
            .unwrap();
        let mut next = first.accept_socket().await.unwrap().unwrap();
        // Refilled attempt allowance cannot bypass the still-occupied peer slot.
        assert!(!first.admit_socket(&mut next));
    }

    async fn test_tcp_acceptor(maximum: usize) -> TcpAcceptor {
        TcpAcceptor {
            bootstrap: None,
            listener: tcp::Listener::bind("127.0.0.1:0", maximum).await.unwrap(),
            settings: accept_settings(),
        }
    }
    #[cfg(feature = "websocket")]
    async fn test_ws_acceptor(maximum: usize) -> WebSocketAcceptor {
        let mut settings = accept_settings();
        Arc::get_mut(&mut settings.security).unwrap().carrier = Carrier::WebSocket;
        WebSocketAcceptor {
            socket: tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
            local_admission: Arc::new(Semaphore::new(maximum)),
            tls: WebSocketTls::Loopback,
            settings,
        }
    }
    #[tokio::test(start_paused = true)]
    async fn managed_tcp_setup_and_accept_failures_retry_with_controls_and_child_progress() {
        socket_setup_retry_controls_and_child(test_tcp_acceptor(2).await).await;
    }
    #[cfg(feature = "websocket")]
    #[tokio::test(start_paused = true)]
    async fn managed_ws_setup_and_accept_failures_retry_with_controls_and_child_progress() {
        socket_setup_retry_controls_and_child(test_ws_acceptor(2).await).await;
    }

    fn client_security(settings: &mut ServerSettings) -> ClientConfig {
        use syntra_core::secure_channel::{generate_server_key, Context};
        let (private_key, public) = generate_server_key().unwrap();
        let server = Arc::get_mut(&mut settings.security).unwrap();
        server.private_key = private_key;
        ClientConfig {
            context: Context {
                mode: server.mode,
                carrier: server.carrier,
                server_key_id: server.server_key_id,
                scope: server.scope.clone(),
                handle: [0; 8],
                epoch: 0,
            },
            server_public_key: public,
            authorization_key: None,
        }
    }

    #[tokio::test]
    async fn directed_enqueue_requires_one_published_binding_through_ready_handoff() {
        // Exercise the normal two phases separately. Both peers complete real
        // protected setup; the supervisor explicitly publishes each returned Host.
        async fn establish(
            state: &Arc<ServerState>,
            id: u64,
            subject: &'static str,
        ) -> (ConnectionOwner, HostHandle, ClientHandle) {
            let mut settings = accept_settings();
            let security = client_security(&mut settings);
            let mut budget = EstablishmentBudget::new(
                settings.authenticator.elapsed_clock(),
                settings.limits.attempt_timeout,
            )
            .unwrap();
            budget.ready_route = Some(ReadyRoute {
                state: state.clone(),
                id,
                revision: 0,
                scope: Arc::default(),
                peer_ip: None,
                socket_closed: None,
            });
            let owner = ConnectionOwner {
                state: state.clone(),
                id,
                _shared: None,
                _permit: settings
                    .admission
                    .permits
                    .clone()
                    .try_acquire_owned()
                    .unwrap(),
            };
            lock(&state.status).admitted += 1;
            let (a, b) = tokio::io::duplex(8192);
            let auth: Arc<dyn syntra_runtime::Authenticator> =
                Arc::new(syntra_runtime::StaticToken::new(vec![1], subject));
            let (host, client) = tokio::join!(
                tcp::accept_stream_with_budget(
                    a,
                    &settings.security,
                    Arc::new(move |_: &syntra_core::secure_channel::VerifiedIdentity| Ok(
                        auth.clone()
                    )),
                    settings.handler,
                    (settings.runtime, settings.limits),
                    budget
                ),
                tcp::connect_stream(b, security, vec![1], Default::default(), Default::default())
            );
            (owner, host.unwrap(), client.unwrap())
        }
        let (state, _) = accept_state();
        let router = ManagedServer {
            state: state.clone(),
            address: "127.0.0.1:1".parse().unwrap(),
        };
        let (a, first, first_peer) = establish(&state, 1, "device").await;
        assert_eq!(router.status().ready, 0);
        assert!(router.try_notify_subject("device", vec![0]).is_err());
        assert!(state.publish(1, &first.host));
        let (b, sibling, sibling_peer) = establish(&state, 2, "sibling").await;
        assert!(state.publish(2, &sibling.host));
        let (c, replacement, next_peer) = establish(&state, 3, "device").await;
        assert_eq!(router.status().ready, 2);
        assert!(router.try_notify_subject("device", vec![1]).is_err());
        router.try_notify_subject("sibling", vec![2]).unwrap();
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(2),
                sibling_peer.conn.next_notification()
            )
            .await
            .unwrap(),
            Some(vec![2])
        );
        // A handoff can be cancelled instead of published. Its admission
        // owner removes only that claim and does not decrement ready count.
        replacement.close().await;
        drop(c);
        assert_eq!(router.status().ready, 2);
        router.try_notify_subject("device", vec![3]).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), first_peer.conn.next_notification())
                .await
                .unwrap(),
            Some(vec![3])
        );
        first.close().await;
        sibling.close().await;
        drop((first_peer, next_peer, sibling_peer, a, b));
        assert!(lock(&state.hosts).is_empty());
        assert_eq!(router.status().admitted, 0);
        assert_eq!(router.status().ready, 0);
    }

    async fn without_advancing_time<F: Future>(future: F) -> F::Output {
        let now = tokio::time::Instant::now();
        // A live blocking task inhibits paused-clock auto-advance while real
        // socket/worker wakeups drive progress, without a scheduler poll quota.
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let mut watchdog = tokio::task::spawn_blocking(move || {
            let _ = wait.recv_timeout(Duration::from_secs(5));
        });
        let result = tokio::select! {
            biased;
            result = future => result,
            _ = &mut watchdog => panic!("I/O did not progress without advancing time"),
        };
        // Dropping the sender also releases the worker on cancellation/panic.
        drop(done);
        watchdog.await.expect("I/O watchdog worker");
        assert_eq!(tokio::time::Instant::now(), now);
        result
    }

    #[tokio::test(start_paused = true)]
    async fn progress_without_advancing_time_is_not_limited_by_poll_count() {
        let mut polls = 0;
        without_advancing_time(std::future::poll_fn(|cx| {
            polls += 1;
            if polls > 10_000 {
                Poll::Ready(())
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }))
        .await;
        assert_eq!(polls, 10_001);
    }

    #[tokio::test(start_paused = true)]
    async fn progress_without_advancing_time_waits_for_external_wakeup() {
        let (send, receive) = tokio::sync::oneshot::channel();
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let _ = send.send(9);
        });
        let response = without_advancing_time(async {
            tokio::select! {
                biased;
                _ = tokio::time::sleep(Duration::from_millis(1)) => {
                    panic!("protocol time advanced while waiting for external work");
                }
                result = receive => result.unwrap(),
            }
        })
        .await;
        assert_eq!(response, 9);
        worker.join().unwrap();
    }

    async fn live_host_during_backoff<A: InjectAccept>(
        inner: A,
        accepted: (tokio::net::TcpStream, SocketAddr),
        connect: impl Future<Output = Result<ClientHandle, Error>>,
    ) {
        let faults = Arc::new(SocketFaults::default());
        lock(&faults.sockets).extend([Ok(accepted), Err(resource_error())]);
        let address = inner.local_addr().unwrap();
        let admission = inner.settings().admission.clone();
        let (state, shared) = accept_state();
        let acceptor = InjectedAcceptor {
            inner,
            faults: faults.clone(),
        };
        let run = tokio::spawn(serve(acceptor, state.clone(), shared.clone(), address));
        let now = tokio::time::Instant::now();
        let client = without_advancing_time(connect).await.unwrap();
        assert_eq!(lock(&state.status).ready, 1);
        assert_eq!(faults.calls.load(Ordering::SeqCst), 2);
        let response =
            without_advancing_time(client.conn.call("/test.Service/Echo", vec![7, 8, 9], 1000))
                .await
                .unwrap();
        assert_eq!(response, vec![7, 8, 9]);
        assert_eq!(tokio::time::Instant::now(), now);
        assert_eq!(faults.calls.load(Ordering::SeqCst), 2);
        state.apply(Controls {
            stopped: true,
            ..Default::default()
        });
        without_advancing_time(run).await.unwrap();
        client.close().await;
        assert_eq!(admission.available(), admission.maximum);
        assert_eq!(lock(&shared.state).report.failed_supervisors, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn managed_tcp_live_host_rpc_progresses_during_accept_backoff() {
        let mut acceptor = test_tcp_acceptor(2).await;
        let security = client_security(&mut acceptor.settings);
        let (peer, accepted) = accepted_pair().await;
        live_host_during_backoff(
            acceptor,
            accepted,
            tcp::connect_stream(
                peer,
                security,
                vec![],
                ConnectionConfig::default(),
                Limits::default(),
            ),
        )
        .await;
    }

    #[cfg(feature = "websocket")]
    #[tokio::test(start_paused = true)]
    async fn managed_ws_live_host_rpc_progresses_during_accept_backoff() {
        let mut acceptor = test_ws_acceptor(2).await;
        let security = client_security(&mut acceptor.settings);
        let (peer, accepted) = accepted_pair().await;
        live_host_during_backoff(
            acceptor,
            accepted,
            websocket::connect_stream_with_budget(
                peer,
                "ws://127.0.0.1/syntra/1.0/ws",
                security,
                vec![],
                ConnectionConfig::default(),
                Limits::default(),
                EstablishmentBudget::new(
                    crate::pump::default_elapsed_clock(),
                    Duration::from_secs(15),
                )
                .unwrap(),
            ),
        )
        .await;
    }

    async fn socket_admission_cancellation_and_closure<A: InjectAccept>(inner: A) {
        use tokio::io::AsyncReadExt;
        let admission = inner.settings().admission.clone();
        let held = admission
            .permits
            .clone()
            .acquire_many_owned(admission.maximum as u32)
            .await
            .unwrap();
        let (state, shared) = accept_state();
        let faults = Arc::new(SocketFaults::default());
        let acceptor = InjectedAcceptor {
            inner,
            faults: faults.clone(),
        };
        let (mut peer, accepted) = accepted_pair().await;
        lock(&faults.sockets).push_back(Ok(accepted));
        let mut accepting = Box::pin(accept_admitted(&acceptor, state.clone()));
        assert!(accepting.as_mut().now_or_never().is_none());
        assert_eq!(lock(&state.status).waiting_admission, 1);
        drop(accepting);
        assert_eq!(lock(&state.status).waiting_admission, 0);
        assert_eq!(
            admission.available(),
            0,
            "cancellation must not release another owner's permits"
        );
        assert_eq!(
            peer.read_u8().await.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        drop(held);

        // A pending raw accept also owns local admission; dropping it must release it.
        let mut accepting = Box::pin(accept_admitted(&acceptor, state.clone()));
        assert!(accepting.as_mut().now_or_never().is_none());
        drop(accepting);
        let (mut peer, accepted) = accepted_pair().await;
        lock(&faults.sockets).push_back(Ok(accepted));
        let accepted = accept_admitted(&acceptor, state.clone())
            .now_or_never()
            .expect("both local and shared admission must be reusable")
            .unwrap()
            .unwrap();
        assert_eq!(admission.available(), admission.maximum - 1);
        drop(accepted);
        assert_eq!(
            peer.read_u8().await.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        assert_socket_released(&state, &admission);

        let (mut peer, accepted) = accepted_pair().await;
        lock(&faults.sockets).push_back(Ok(accepted));
        admission.permits.close();
        let address = acceptor.local_addr().unwrap();
        let calls = faults.calls.load(Ordering::SeqCst);
        serve(acceptor, state.clone(), shared.clone(), address)
            .now_or_never()
            .expect("closed shared admission must stop without delay");
        assert_eq!(faults.calls.load(Ordering::SeqCst), calls + 1);
        assert_eq!(
            peer.read_u8().await.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        assert_eq!(lock(&state.status).waiting_admission, 0);
        assert_eq!(lock(&state.status).failed_tasks, 1);
        assert_eq!(lock(&shared.state).report.failed_supervisors, 1);
        assert!(lock(&state.status).stopped);
    }
    #[tokio::test(start_paused = true)]
    async fn managed_tcp_admission_cancellation_releases_socket_and_closed_shared_is_terminal() {
        socket_admission_cancellation_and_closure(test_tcp_acceptor(1).await).await;
    }
    #[cfg(feature = "websocket")]
    #[tokio::test(start_paused = true)]
    async fn managed_ws_admission_cancellation_releases_socket_and_closed_shared_is_terminal() {
        socket_admission_cancellation_and_closure(test_ws_acceptor(1).await).await;
    }

    #[cfg(feature = "websocket")]
    #[tokio::test(start_paused = true)]
    async fn managed_ws_listener_address_failure_and_closed_local_admission_are_terminal() {
        use tokio::io::AsyncReadExt;
        let acceptor = test_ws_acceptor(1).await;
        let (mut peer, accepted) = accepted_pair().await;
        let result = acceptor
            .accept_socket_with(
                async { Ok(accepted) },
                || Err(Error::Io(std::io::ErrorKind::ConnectionAborted.into())),
                |_| panic!("local_addr failure must precede accepted-socket setup"),
            )
            .await;
        assert!(matches!(
            result,
            Err(tcp::AcceptError::Terminal(Error::Io(_)))
        ));
        assert_eq!(acceptor.local_admission.available_permits(), 1);
        assert_eq!(acceptor.settings.admission.available(), 2);
        assert_eq!(
            peer.read_u8().await.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        acceptor.local_admission.close();
        assert!(matches!(
            acceptor.accept_socket().now_or_never(),
            Some(Err(tcp::AcceptError::Terminal(Error::Closed)))
        ));
        assert_eq!(acceptor.local_admission.available_permits(), 1);
    }

    #[test]
    fn ordinary_and_budget_clients_share_registration_controls_and_owned_shutdown() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for budget_aware in [false, true] {
            let mut network = Network::new(NetworkConfig::default()).unwrap();
            network.pause();
            network.network_available(false);
            let calls = Arc::new(AtomicUsize::new(0));
            let config = ReconnectConfig {
                attempt_timeout: Duration::from_secs(1),
                reconnect_budget: Duration::from_millis(200),
                max_attempts: 1,
                base_backoff: Duration::from_millis(1),
                max_backoff: Duration::from_millis(1),
                close_timeout: Duration::from_secs(1),
                start_paused: false,
                initial_network_available: true,
            };
            let (reported, receive) = std::sync::mpsc::channel();
            let operation = if budget_aware {
                let calls = calls.clone();
                network.client_with_budget(config, move |budget| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    reported
                        .send(Some(
                            budget
                                .deadline()
                                .saturating_duration_since(budget.clock.now()),
                        ))
                        .unwrap();
                    async move {
                        budget
                            .run(std::future::pending::<Result<ClientHandle, Error>>())
                            .await?
                    }
                })
            } else {
                let calls = calls.clone();
                network.client(config, move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    reported.send(None).unwrap();
                    std::future::pending::<Result<ClientHandle, Error>>()
                })
            }
            .unwrap();
            let client = operation.wait(Duration::from_secs(2)).unwrap().unwrap();
            assert_eq!(client.status(), LifecycleStatus::Paused);
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            let external = Builder::new_current_thread().enable_all().build().unwrap();
            let wait_for = |predicate: fn(&LifecycleStatus) -> bool| {
                let mut status = client.subscribe_status();
                external.block_on(async {
                    tokio::time::timeout(Duration::from_secs(2), async {
                        loop {
                            if predicate(&status.snapshot()) {
                                break;
                            }
                            status.changed().await.unwrap();
                        }
                    })
                    .await
                    .unwrap();
                });
            };
            network.resume();
            wait_for(|s| matches!(s, LifecycleStatus::Offline));
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            network.network_available(true);
            wait_for(|s| {
                matches!(
                    s,
                    LifecycleStatus::Exhausted {
                        attempts: 1,
                        last_failure: Some(crate::client::Failure::Timeout)
                    }
                )
            });
            let remaining = receive.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(remaining.is_some(), budget_aware);
            if let Some(remaining) = remaining {
                assert!(remaining <= Duration::from_millis(200));
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let report = network.shutdown(Duration::from_secs(2));
            assert!(report.complete);
            assert_eq!(report.pending_operations, 0);
            assert_eq!(report.failed_supervisors, 0);
        }
    }

    #[cfg(feature = "http")]
    #[test]
    fn http_owner_failures_propagate_to_network_report_and_events() {
        let mut network = Network::new(NetworkConfig::default()).unwrap();
        let mut events = network.events();
        record_http_completion(
            &network.shared,
            http::ServerStatus {
                failed_tasks: 2,
                stopped: true,
                ..Default::default()
            },
        );
        record_http_completion(&network.shared, http::ServerStatus::default());
        assert_eq!(network.report().failed_supervisors, 3);
        assert_eq!(events.try_recv().unwrap(), NetworkEvent::SupervisorFailed);
        assert_eq!(events.try_recv().unwrap(), NetworkEvent::SupervisorFailed);
        let report = network.shutdown(Duration::from_secs(2));
        assert!(report.complete);
        assert_eq!(report.failed_supervisors, 3);
    }

    #[cfg(feature = "websocket")]
    #[test]
    fn managed_ws_checks_actual_binding_and_peer() {
        for (binding, peer, allowed) in [
            ("127.0.0.1:1234", "127.0.0.2:5678", true),
            ("[::1]:1234", "[::1]:5678", true),
            ("127.0.0.1:1234", "192.0.2.1:5678", false),
            ("[::1]:1234", "[2001:db8::1]:5678", false),
            ("0.0.0.0:1234", "127.0.0.1:5678", false),
            ("[::]:1234", "[::1]:5678", false),
        ] {
            assert_eq!(
                loopback_socket(binding.parse().unwrap(), peer.parse().unwrap()),
                allowed
            );
        }
    }

    struct ObserveStatus {
        status: Mutex<crate::client::StatusReceiver>,
        observed: Mutex<Vec<LifecycleStatus>>,
    }
    impl std::task::Wake for ObserveStatus {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            let status = lock(&self.status).snapshot();
            lock(&self.observed).push(status);
        }
    }

    #[test]
    fn managed_offline_updates_never_publish_an_implicit_resume() {
        let mut network = Network::new(NetworkConfig {
            worker_threads: 2,
            ..Default::default()
        })
        .unwrap();
        let external = Builder::new_current_thread().enable_all().build().unwrap();
        // Keep the reconnect owner unpolled while inspecting the synchronous
        // control publications. This makes an intermediate resume observable
        // deterministically, rather than hoping a worker wins a race.
        let reconnect = {
            let _entered = external.enter();
            Arc::new(
                ReconnectingClient::new(
                    ReconnectConfig {
                        attempt_timeout: Duration::from_secs(1),
                        reconnect_budget: Duration::from_secs(10),
                        max_attempts: 2,
                        base_backoff: Duration::from_millis(10),
                        max_backoff: Duration::from_millis(20),
                        close_timeout: Duration::from_secs(1),
                        start_paused: false,
                        initial_network_available: false,
                    },
                    || async { panic!("offline managed controls must not dial") },
                )
                .unwrap(),
            )
        };
        let state = Arc::new(ClientState {
            status: Mutex::new(reconnect.subscribe_status()),
            client: Mutex::new(Some(reconnect.clone())),
        });
        network.shared.register(state.clone());
        network.network_available(false);
        let observer = Arc::new(ObserveStatus {
            status: Mutex::new(reconnect.subscribe_status()),
            observed: Mutex::new(Vec::new()),
        });
        let waker = std::task::Waker::from(observer.clone());
        let mut cx = Context::from_waker(&waker);
        for update in 0..32 {
            let mut status = reconnect.subscribe_status();
            status.snapshot();
            let mut changed = Box::pin(status.changed());
            assert!(changed.as_mut().poll(&mut cx).is_pending());
            match update % 3 {
                0 => network.network_available(false),
                1 => network.pause(),
                _ => network.resume(), // Remains offline; not a manual dial permit.
            }
            assert!(changed.as_mut().poll(&mut cx).is_ready());
        }
        let observed = lock(&observer.observed);
        assert_eq!(observed.len(), 32);
        assert!(
            observed
                .iter()
                .all(|status| matches!(status, LifecycleStatus::Offline | LifecycleStatus::Paused)),
            "unexpected intermediate control publication: {observed:?}"
        );
        drop(observed);
        assert!(network.shutdown(Duration::from_secs(1)).complete);
        lock(&state.client).take();
        let mut reconnect = Arc::try_unwrap(reconnect).ok().unwrap();
        external.block_on(reconnect.close()).unwrap();
    }

    #[test]
    fn abandoned_result_producer_wakes_a_std_waiter_with_failure() {
        let (operation, producer) = result_pair::<()>();
        drop(producer);
        assert_eq!(
            operation.wait(Duration::from_secs(1)),
            Err(WaitError::OwnerFailed)
        );
    }
}
