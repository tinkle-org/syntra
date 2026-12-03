//! One immutable enrollment and one exact allowlist; the managed network owns
//! every socket and the shared Host owns authentication, deadlines and leases.
#[path = "gateway.rs"]
mod gateway;
#[path = "provider_gateway.rs"]
pub(in crate::production) mod provider_gateway;
#[path = "sdk_server.rs"]
mod sdk_server;

use super::{returning_context, returning_context_on, syntra_view_t};
use crate::production::{
    boundary, buffer, completion, config, syntra_bytes_t, write, AbiResult, DispatchPolicy,
    Dispatches, ForeignHandler, INCOMPLETE, INTERNAL, INVALID, LIMIT, MISMATCH, OK, STALE,
    SYNTRA_ABI_VERSION,
};
use std::{
    collections::HashSet,
    ptr,
    sync::{Arc, Mutex},
    time::Duration,
};
use syntra_core::{
    secure_channel::{Carrier, Context, Error, KeyStore, Secret32, ServerConfig, VerifiedIdentity},
    MAX_CREDENTIAL_BYTES,
};
use syntra_net::network::{
    Admission, ListenerExit, ManagedServer, Network, Operation, TcpServerConfig,
};
use syntra_runtime::{AuthError, Authenticator, Principal, StaticToken};

#[repr(C)]
pub struct syntra_listener_config_t {
    address: syntra_view_t,
    scope: syntra_view_t,
    private_key: syntra_view_t,
    credential: syntra_view_t,
    handle: syntra_view_t,
    authorization_key: syntra_view_t,
    server_key_id: u32,
    epoch: u64,
    methods: syntra_view_t,
}

struct Enrollment {
    context: Context,
    key: Secret32,
}
impl KeyStore for Enrollment {
    fn lookup(&self, context: &Context) -> Result<Secret32, Error> {
        if context != &self.context {
            return Err(Error::Authentication);
        }
        Ok(Secret32::from_borrowed(self.key.expose()))
    }
}

// Listener-local subject, not a connection ID, credential, or portable identity.
const SUBJECT: &str = "returning-enrollment";
struct Allowlist(HashSet<String>);
impl Allowlist {
    fn parse(bytes: Vec<u8>) -> AbiResult<Self> {
        let mut paths = HashSet::new();
        for path in std::str::from_utf8(&bytes)
            .map_err(|_| INVALID)?
            .split('\n')
        {
            syntra_core::validate_method(path).map_err(|_| INVALID)?;
            if paths.len() == 64 || !paths.insert(path.to_owned()) {
                return Err(INVALID);
            }
        }
        Ok(Self(paths))
    }
}
impl DispatchPolicy for Allowlist {
    fn authorize(&self, principal: &Principal, method: &str) -> Result<(), AuthError> {
        if principal.subject == SUBJECT && self.0.contains(method) {
            Ok(())
        } else {
            Err(AuthError::denied())
        }
    }
}

impl syntra_listener_config_t {
    unsafe fn copy(
        &self,
        dispatches: Arc<Mutex<Dispatches>>,
        carrier: Carrier,
    ) -> AbiResult<TcpServerConfig> {
        // SAFETY: caller keeps the config and all counted inputs live and immutable
        // through open. Only bounded owned copies enter network tasks.
        let (address, context, key, private_key, policy) = unsafe {
            (
                self.address.address()?,
                returning_context_on(
                    self.scope,
                    self.handle,
                    self.epoch,
                    self.server_key_id,
                    carrier,
                )?,
                self.authorization_key.nonzero_secret()?,
                self.private_key.nonzero_secret()?,
                Allowlist::parse(self.methods.copy(16_384)?)?,
            )
        };
        if self.credential.len == 0 {
            return Err(INVALID);
        }
        // IPv4-mapped IPv6 must not smuggle in a wildcard/multicast bind.
        let ip = address.ip().to_canonical();
        if ip.is_unspecified() || ip.is_multicast() {
            return Err(INVALID);
        }
        // SAFETY: bounded copy of the caller's immutable view. Move it directly
        // into StaticToken's Zeroizing owner, including on later bind failure.
        let login: Arc<dyn Authenticator> = Arc::new(StaticToken::new(
            unsafe { self.credential.copy(MAX_CREDENTIAL_BYTES)? },
            SUBJECT,
        ));
        let security = ServerConfig {
            mode: context.mode,
            carrier: context.carrier,
            server_key_id: context.server_key_id,
            scope: context.scope.clone(),
            private_key,
            store: Some(Arc::new(Enrollment {
                context: context.clone(),
                key,
            })),
        };
        Ok(TcpServerConfig {
            address,
            admission: Admission::new(LIMIT).map_err(|_| INTERNAL)?,
            security: Arc::new(security),
            authenticator: Arc::new(move |id: &VerifiedIdentity| {
                if id.context() != &context {
                    return Err(AuthError::unauthenticated());
                }
                Ok(login.clone())
            }),
            handler: Arc::new(ForeignHandler { policy, dispatches }),
            runtime: config(),
            limits: Default::default(),
        })
    }
}

#[allow(non_camel_case_types)]
pub struct syntra_listener_t {
    network: Option<Network>, // None only after observing complete runtime teardown
    dispatches: Arc<Mutex<Dispatches>>,
    gateway: Option<gateway::Control>,
    provider: Option<provider_gateway::Control>,
}

impl syntra_listener_t {
    /// Leave dispatch fenced until the caller has a registered owner to drain it.
    unsafe fn bind_fenced(c: *const syntra_listener_config_t) -> AbiResult<(Self, u16)> {
        unsafe {
            Self::bind_fenced_on(c, Carrier::Tcp, |network, config| {
                network.listen_tcp(config)
            })
        }
    }

    unsafe fn bind_fenced_on(
        c: *const syntra_listener_config_t,
        carrier: Carrier,
        bind: impl FnOnce(
            &Network,
            TcpServerConfig,
        ) -> Result<
            Operation<Result<ManagedServer, syntra_net::Error>>,
            syntra_net::Error,
        >,
    ) -> AbiResult<(Self, u16)> {
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(INVALID);
        }
        let dispatches = Arc::new(Mutex::new(Dispatches {
            closed: true,
            ..Default::default()
        }));
        // SAFETY: only copied provisioning and Rust-owned policy enter the network.
        let config = unsafe {
            c.as_ref()
                .ok_or(INVALID)?
                .copy(dispatches.clone(), carrier)?
        };
        let network = Network::new(Default::default()).map_err(|_| INTERNAL)?;
        let server = bind(&network, config)
            .map_err(|_| INTERNAL)?
            .wait(Duration::from_secs(5))
            .map_err(|_| INTERNAL)?
            .map_err(|_| INTERNAL)?;
        Ok((
            Self {
                network: Some(network),
                dispatches,
                gateway: None,
                provider: None,
            },
            server.local_addr().port(),
        ))
    }

    fn take(&self) -> AbiResult<(u64, String, Vec<u8>)> {
        let next = self.dispatches.lock().map_err(|_| INTERNAL)?.take();
        // A bound listener is the network's sole supervisor. Don't poll an
        // empty queue forever if that task exited unexpectedly.
        if matches!(next, Err(crate::production::EMPTY))
            && self
                .network
                .as_ref()
                .is_none_or(|n| n.report().pending_operations == 0)
        {
            return Err(INTERNAL);
        }
        next
    }

    fn listener_exit(&self) -> AbiResult<ListenerExit> {
        self.network
            .as_ref()
            .and_then(Network::latest_listener_exit)
            .ok_or(INTERNAL)
    }

    fn cleanup_queue(&self) -> std::sync::MutexGuard<'_, Dispatches> {
        // Poison must stop new deliveries, not strand taken leases. The map
        // always owns every unacknowledged lease, even on an unwinding path.
        self.dispatches.lock().unwrap_or_else(|e| {
            let mut q = e.into_inner();
            q.closed = true;
            q
        })
    }

    fn poll_close(&mut self) -> AbiResult<i32> {
        let pending = {
            let mut q = self.cleanup_queue();
            q.closed = true;
            q.slots.retain(|_, d| d.method.is_none());
            !q.slots.is_empty()
        };
        if let Some(network) = &mut self.network {
            let report = network.shutdown(Duration::ZERO);
            let provider_pending = self.provider.as_ref().is_some_and(|p| p.pending());
            if pending || provider_pending || !report.complete || report.pending_operations != 0 {
                return Ok(INCOMPLETE);
            }
            self.network = None;
            if report.failed_supervisors != 0 || self.dispatches.is_poisoned() {
                return Err(INTERNAL); // owner still live; retry releases it
            }
        }
        Ok(OK)
    }
}

#[no_mangle]
pub unsafe extern "C" fn syntra_listener_open(
    abi: u32,
    c: *const syntra_listener_config_t,
    out: *mut *mut syntra_listener_t,
    port: *mut u16,
) -> i32 {
    boundary(|| {
        let out = ptr::NonNull::new(out).ok_or(INVALID)?;
        // SAFETY: the caller supplies writable, aligned storage, possibly uninitialized.
        unsafe { out.write(ptr::null_mut()) };
        let port = ptr::NonNull::new(port).ok_or(INVALID)?;
        // SAFETY: the port slot is writable, aligned and disjoint from the handle slot.
        unsafe { port.write(0) };
        if abi != SYNTRA_ABI_VERSION {
            return Err(MISMATCH);
        }
        // SAFETY: caller keeps config and counted inputs live until return.
        let (listener, bound) = unsafe { syntra_listener_t::bind_fenced(c)? };
        let owner = Box::new(listener);
        owner.dispatches.lock().map_err(|_| INTERNAL)?.closed = false;
        // SAFETY: no fallible work after publishing the sole owner.
        unsafe {
            port.write(bound);
            out.write(Box::into_raw(owner));
        }
        Ok(OK)
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_listener_take(
    p: *mut syntra_listener_t,
    token: *mut u64,
    method: *mut syntra_bytes_t,
    payload: *mut syntra_bytes_t,
) -> i32 {
    boundary(|| {
        // SAFETY: all outputs disjoint, writable; no concurrent close.
        let owner = unsafe {
            write(token, 0)?;
            write(method, Default::default())?;
            write(payload, Default::default())?;
            p.as_ref().ok_or(INVALID)?
        };
        let (id, name, data) = owner.take()?;
        // SAFETY: initialized outputs checked above; Rust buffers transfer once.
        unsafe {
            buffer(name.into_bytes(), &mut (*method).data, &mut (*method).len)?;
            buffer(data, &mut (*payload).data, &mut (*payload).len)?;
            token.write(id);
        }
        Ok(OK)
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_listener_cancelled(
    p: *mut syntra_listener_t,
    token: u64,
    out: *mut u32,
) -> i32 {
    boundary(|| {
        // SAFETY: checked output, shared live owner, no concurrent close.
        let owner = unsafe {
            write(out, 0)?;
            p.as_ref().ok_or(INVALID)?
        };
        let q = owner.cleanup_queue();
        let d = q
            .slots
            .get(&token)
            .filter(|d| d.method.is_none())
            .ok_or(STALE)?;
        let cancelled = q.closed || d.cancelled();
        // SAFETY: out was validated before querying the lease.
        unsafe {
            out.write(u32::from(cancelled));
        }
        Ok(OK)
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_listener_complete(
    p: *mut syntra_listener_t,
    token: u64,
    code: i32,
    result: syntra_view_t,
) -> i32 {
    boundary(|| {
        // SAFETY: borrowed result copied before token consumption; no concurrent close.
        let (owner, outcome) = unsafe {
            (
                p.as_ref().ok_or(INVALID)?,
                completion(code, result.data, result.len)?,
            )
        };
        owner.cleanup_queue().complete(token, outcome)
    })
}

#[no_mangle]
pub unsafe extern "C" fn syntra_listener_close(p: *mut syntra_listener_t) -> i32 {
    boundary(|| {
        // SAFETY: the caller excludes *all* concurrent accesses during every close.
        let owner = unsafe { p.as_mut() }.ok_or(INVALID)?;
        let rc = owner.poll_close()?;
        if rc == OK {
            // SAFETY: drained, exclusive, originally returned by Box::into_raw.
            drop(unsafe { Box::from_raw(p) });
        }
        Ok(rc)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poisoned_listener_reports_failure_without_stranding_owner() {
        let owner = Box::new(syntra_listener_t {
            network: Some(Network::new(Default::default()).unwrap()),
            dispatches: Default::default(),
            gateway: None,
            provider: None,
        });
        let q = owner.dispatches.clone();
        assert_eq!(
            boundary(|| {
                let _guard = q.lock().unwrap();
                panic!("test dispatch panic");
            }),
            INTERNAL
        );
        let p = Box::into_raw(owner);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        // SAFETY: one exclusive caller, retain on every non-OK, no use after OK.
        unsafe {
            loop {
                match syntra_listener_close(p) {
                    INTERNAL => break,
                    INCOMPLETE if std::time::Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    rc => panic!("unexpected close status {rc}"),
                }
            }
            assert_eq!(syntra_listener_close(p), OK);
        }
    }
}
