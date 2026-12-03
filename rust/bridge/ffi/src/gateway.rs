//! Ephemeral, listener-local enrollment authority. Only the embedding application
//! can install a peer; no remote method is implicitly an enrollment operation.
use super::*;
use crate::production::{BUSY, CLOSED};
use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
};
use syntra_core::secure_channel::{Carrier, Mode};
use syntra_net::{network::ManagedServer, AuthenticatorFactory, ConnectionAuthorization};

const BOOTSTRAP: &str = "bootstrap";
const MAX_PEERS: usize = 32;

#[repr(C)]
pub struct syntra_gateway_config_t {
    address: syntra_view_t,
    scope: syntra_view_t,
    private_key: syntra_view_t,
    bootstrap_credential: syntra_view_t,
    bootstrap_methods: syntra_view_t,
    returning_methods: syntra_view_t,
    server_key_id: u32,
}

struct Gate(AtomicBool);
impl ConnectionAuthorization for Gate {
    fn locally_valid(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    fn check(&self) -> Pin<Box<dyn Future<Output = Result<(), AuthError>> + Send + '_>> {
        Box::pin(std::future::ready(
            self.locally_valid()
                .then_some(())
                .ok_or_else(AuthError::unauthenticated),
        ))
    }
    fn interval(&self) -> Duration {
        Duration::from_millis(100)
    }
    fn read_timeout(&self) -> Duration {
        Duration::from_millis(100)
    }
    fn close_timeout(&self) -> Duration {
        syntra_net::Limits::default().close_timeout
    }
}

struct Peer {
    epoch: u64,
    key: Secret32,
    login: Arc<StaticToken>,
    gate: Arc<Gate>,
}

struct Registry {
    scope: Vec<u8>,
    server_key_id: u32,
    // None is a tombstone: a late callback/handshake can never target a
    // replacement device. Revoked entries still count against MAX_PEERS.
    peers: Mutex<BTreeMap<u64, Option<Peer>>>,
    returning_methods: Allowlist,
}

fn subject(id: u64) -> String {
    format!("returning:{id}")
}

impl Registry {
    fn matches(&self, c: &Context) -> bool {
        c.carrier == Carrier::Tcp && c.server_key_id == self.server_key_id && c.scope == self.scope
    }

    fn with_peer<T>(&self, c: &Context, read: impl FnOnce(&Peer) -> T) -> Option<T> {
        if !self.matches(c) || c.mode != Mode::Returning {
            return None;
        }
        self.peers
            .lock()
            .ok()?
            .get(&u64::from_be_bytes(c.handle))?
            .as_ref()
            .filter(|p| p.epoch == c.epoch)
            .map(read)
    }

    fn active(&self, id: u64) -> AbiResult<()> {
        self.peers
            .lock()
            .map_err(|_| INTERNAL)?
            .get(&id)
            .and_then(Option::as_ref)
            .map(|_| ())
            .ok_or(STALE)
    }

    fn authorized_peer(&self, p: &Principal, method: &str) -> Result<u64, AuthError> {
        if self.returning_methods.0.contains(method) {
            if let Some(id) = p
                .subject
                .strip_prefix("returning:")
                .and_then(|s| s.parse().ok())
            {
                self.active(id).map_err(|_| AuthError::unauthenticated())?;
                return Ok(id);
            }
        }
        Err(AuthError::denied())
    }
}

impl KeyStore for Registry {
    fn lookup(&self, c: &Context) -> Result<Secret32, Error> {
        self.with_peer(c, |p| Secret32::from_borrowed(p.key.expose()))
            .ok_or(Error::Authentication)
    }
}
impl AuthenticatorFactory for Registry {
    fn create(&self, identity: &VerifiedIdentity) -> Result<Arc<dyn Authenticator>, AuthError> {
        let c = identity.context();
        self.with_peer(c, |p| p.login.clone() as Arc<dyn Authenticator>)
            .ok_or_else(AuthError::unauthenticated)
    }
    fn connection_authorization(
        &self,
        identity: &VerifiedIdentity,
    ) -> Result<Option<Arc<dyn ConnectionAuthorization>>, AuthError> {
        let c = identity.context();
        self.with_peer(c, |p| {
            Some(p.gate.clone() as Arc<dyn ConnectionAuthorization>)
        })
        .ok_or_else(AuthError::unauthenticated)
    }
}

struct BootstrapMethods(Allowlist);
impl DispatchPolicy for BootstrapMethods {
    fn authorize(&self, p: &Principal, method: &str) -> Result<(), AuthError> {
        (p.subject == BOOTSTRAP && self.0 .0.contains(method))
            .then_some(())
            .ok_or_else(AuthError::denied)
    }
    fn peer(&self, c: Option<&syntra_runtime::RequestContext>, method: &str) -> AbiResult<u64> {
        self.authorize(&c.and_then(|c| c.bound_principal()).ok_or(CLOSED)?, method)
            .map(|()| 0)
            .map_err(|_| STALE)
    }
}

impl DispatchPolicy for Arc<Registry> {
    fn authorize(&self, p: &Principal, method: &str) -> Result<(), AuthError> {
        self.authorized_peer(p, method).map(|_| ())
    }
    fn peer(&self, c: Option<&syntra_runtime::RequestContext>, method: &str) -> AbiResult<u64> {
        self.authorized_peer(&c.and_then(|c| c.bound_principal()).ok_or(CLOSED)?, method)
            .map_err(|_| STALE)
    }
}

pub(super) struct Control {
    registry: Arc<Registry>,
    server: ManagedServer,
}

impl Control {
    pub(super) unsafe fn bind_fenced(
        c: *const syntra_gateway_config_t,
    ) -> AbiResult<(syntra_listener_t, u16)> {
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(INVALID);
        }
        // SAFETY: all config views are immutable and live through this call.
        let c = unsafe { c.as_ref() }.ok_or(INVALID)?;
        if c.bootstrap_credential.len < 32 {
            return Err(INVALID);
        }
        let (address, scope, private_key, bootstrap_methods, returning_methods, login) = unsafe {
            (
                c.address.address()?,
                c.scope.copy(255)?,
                c.private_key.nonzero_secret()?,
                Allowlist::parse(c.bootstrap_methods.copy(16384)?)?,
                Allowlist::parse(c.returning_methods.copy(16384)?)?,
                StaticToken::new(
                    c.bootstrap_credential.copy(MAX_CREDENTIAL_BYTES)?,
                    BOOTSTRAP,
                ),
            )
        };
        if scope.is_empty()
            || std::str::from_utf8(&scope).is_err()
            || !bootstrap_methods.0.is_disjoint(&returning_methods.0)
        {
            return Err(INVALID);
        }
        let registry = Arc::new(Registry {
            scope: scope.clone(),
            server_key_id: c.server_key_id,
            peers: Mutex::default(),
            returning_methods,
        });
        let bootstrap = Arc::new(ServerConfig {
            mode: Mode::Bootstrap,
            carrier: Carrier::Tcp,
            scope: scope.clone(),
            server_key_id: c.server_key_id,
            private_key: Secret32::from_borrowed(private_key.expose()),
            store: None,
        });
        let returning = Arc::new(ServerConfig {
            mode: Mode::Returning,
            carrier: Carrier::Tcp,
            scope,
            server_key_id: c.server_key_id,
            private_key,
            store: Some(registry.clone()),
        });
        let dispatches = Arc::new(Mutex::new(Dispatches {
            closed: true,
            peer_limit: Some(sdk_server::GATEWAY_PEER_LIMIT),
            ..Default::default()
        }));
        use syntra_net::network::{TcpGatewayConfig, TcpModePolicy};
        let login = Arc::new(login);
        let cfg = TcpGatewayConfig {
            address,
            clock: syntra_runtime::elapsed::ElapsedClock::new(),
            admission: Admission::new(LIMIT).map_err(|_| INTERNAL)?,
            bootstrap: TcpModePolicy {
                security: bootstrap,
                authenticator: Arc::new(
                    move |i: &VerifiedIdentity| -> Result<Arc<dyn Authenticator>, AuthError> {
                        if i.context().mode != Mode::Bootstrap {
                            return Err(AuthError::unauthenticated());
                        }
                        Ok(login.clone())
                    },
                ),
                handler: Arc::new(ForeignHandler {
                    policy: BootstrapMethods(bootstrap_methods),
                    dispatches: dispatches.clone(),
                }),
            },
            returning: TcpModePolicy {
                security: returning,
                authenticator: registry.clone(),
                handler: Arc::new(ForeignHandler {
                    policy: registry.clone(),
                    dispatches: dispatches.clone(),
                }),
            },
            runtime: config(),
            limits: Default::default(),
        };
        let network = Network::new(Default::default()).map_err(|_| INTERNAL)?;
        let server = network
            .listen_tcp_gateway(cfg)
            .map_err(|_| INTERNAL)?
            .wait(Duration::from_secs(5))
            .map_err(|_| INTERNAL)?
            .map_err(|_| INTERNAL)?;
        let port = server.local_addr().port();
        Ok((
            syntra_listener_t {
                network: Some(network),
                dispatches,
                gateway: Some(Self { registry, server }),
                provider: None,
            },
            port,
        ))
    }

    pub(super) fn add(&self, c: Context, key: Secret32, credential: Vec<u8>) -> AbiResult<i32> {
        let id = u64::from_be_bytes(c.handle);
        let login = Arc::new(StaticToken::new(credential, subject(id)));
        if !self.registry.matches(&c) {
            return Err(INVALID);
        }
        let mut peers = self.registry.peers.lock().map_err(|_| INTERNAL)?;
        if peers.contains_key(&id)
            || peers
                .values()
                .flatten()
                .any(|p| p.key.expose() == key.expose())
        {
            return Err(INVALID);
        }
        if peers.len() >= MAX_PEERS {
            return Err(BUSY);
        }
        peers.insert(
            id,
            Some(Peer {
                epoch: c.epoch,
                key,
                login,
                gate: Arc::new(Gate(AtomicBool::new(true))),
            }),
        );
        Ok(OK)
    }

    pub(super) fn revoke(&self, id: u64, q: &mut Dispatches) -> AbiResult<i32> {
        // Lock order is dispatch queue then registry, also used by enqueue. A
        // dispatch either sees the tombstone, or is included in this cancellation.
        let mut peers = self.registry.peers.lock().map_err(|_| INTERNAL)?;
        let entry = peers.get_mut(&id).ok_or(STALE)?;
        if let Some(peer) = entry.take() {
            peer.gate.0.store(false, Ordering::Release);
            for d in q.slots.values().filter(|d| d.peer == id) {
                d.cancel.cancel();
            }
            q.reap_undelivered();
        }
        Ok(OK)
    }

    pub(super) fn notify(&self, id: u64, bytes: Vec<u8>) -> AbiResult<i32> {
        self.registry.active(id)?;
        self.server
            .try_notify_subject(&subject(id), bytes)
            .map_err(|_| BUSY)?;
        Ok(OK)
    }
}

#[cfg(test)]
#[path = "gateway_tests.rs"]
mod tests;
