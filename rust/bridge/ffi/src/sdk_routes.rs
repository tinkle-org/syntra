//! Counted, call-scoped route configuration for the managed TCP SDK.
use super::*;
use syntra_net::{
    proxy::{ProxyConfig, ProxyCredentials, ProxyTarget},
    routes::{Endpoint, Route, TcpRoutes, MAX_ROUTES},
};

const DIRECT: u32 = 1;
const SOCKS5: u32 = 2;
const HTTP_CONNECT: u32 = 3;

#[repr(C)]
pub struct syntra_tcp_endpoint_t {
    kind: u32,
    address: syntra_view_t,
    target_host: syntra_view_t,
    target_port: u16,
}

#[repr(C)]
pub struct syntra_tcp_route_t {
    endpoint: syntra_tcp_endpoint_t,
    proxy_username: syntra_view_t,
    proxy_password: syntra_view_t,
}

#[repr(C)]
pub struct syntra_tcp_route_policy_t {
    routes: *const syntra_tcp_route_t,
    route_count: usize,
    allowlist: *const syntra_tcp_endpoint_t,
    allowlist_count: usize,
}

impl syntra_tcp_endpoint_t {
    /// Returns the Rust route identity, after checking the declared hop type.
    unsafe fn decode(&self) -> AbiResult<Endpoint> {
        // SAFETY: the C endpoint views are live for this copy.
        let address = unsafe { self.address.address()? };
        match self.kind {
            DIRECT if self.target_host.len == 0 && self.target_port == 0 => {
                Ok(Endpoint::Tcp(address))
            }
            SOCKS5 | HTTP_CONNECT => {
                let host = String::from_utf8(unsafe { self.target_host.copy(253)? })
                    .map_err(|_| INVALID)?;
                let target = match host.parse() {
                    Ok(ip) => ProxyTarget::ip(ip, self.target_port),
                    Err(_) => ProxyTarget::hostname(host, self.target_port),
                }
                .map_err(|_| INVALID)?;
                Ok(Endpoint::TcpProxy {
                    proxy: address,
                    target,
                })
            }
            _ => Err(INVALID),
        }
    }
}

impl syntra_tcp_route_t {
    /// Convert a route only after its credential-free identity is authorized.
    unsafe fn decode(&self, endpoint: Endpoint) -> AbiResult<Route> {
        let lengths = (self.proxy_username.len, self.proxy_password.len);
        match endpoint {
            Endpoint::Tcp(address) if lengths == (0, 0) => Ok(Route::Tcp(address)),
            Endpoint::TcpProxy { proxy, target } => {
                let credentials = match lengths {
                    (0, 0) => None,
                    (1..=255, 1..=255) => {
                        // Guard the first copy even when the second view is rejected.
                        let mut username =
                            Zeroizing::new(unsafe { self.proxy_username.copy(255)? });
                        let password = unsafe { self.proxy_password.copy(255)? };
                        Some(
                            ProxyCredentials::new(std::mem::take(&mut *username), password)
                                .map_err(|_| INVALID)?,
                        )
                    }
                    _ => return Err(INVALID),
                };
                let proxy = match self.endpoint.kind {
                    SOCKS5 => ProxyConfig::socks5(proxy, credentials),
                    HTTP_CONNECT => ProxyConfig::http_connect(proxy, credentials),
                    _ => return Err(INVALID),
                }
                .map_err(|_| INVALID)?;
                Ok(Route::TcpProxy {
                    proxy: Arc::new(proxy),
                    target,
                })
            }
            _ => Err(INVALID),
        }
    }
}

pub(super) enum TcpPath {
    Direct(SocketAddr),
    Routes(TcpRoutes),
}

impl TcpPath {
    pub(super) fn open(
        self,
        trust: ClientTrust,
        hello: Hello,
        recovery: Option<RecoverySetup>,
    ) -> Result<LaneClient, LaneError> {
        if let Some(recovery) = recovery {
            return recovery.open(self, trust);
        }
        let cfg = CONFIG.clone();
        match (self, trust.context.mode) {
            (Self::Direct(address), Mode::Returning) => {
                LaneClient::tcp_zeroizing(address, cfg, move || Ok(trust.inputs()))
            }
            (Self::Routes(routes), Mode::Returning) => {
                LaneClient::tcp_routes_zeroizing(routes, cfg, move || Ok(trust.inputs()))
            }
            (Self::Direct(address), Mode::Bootstrap) => {
                let (security, credential) = trust.inputs();
                if matches!(hello, Hello::Empty) {
                    LaneClient::tcp_bootstrap_empty_hello(address, cfg, security)
                } else {
                    LaneClient::tcp_bootstrap(address, cfg, security, credential)
                }
            }
            (Self::Routes(routes), Mode::Bootstrap) => {
                let (security, credential) = trust.inputs();
                if matches!(hello, Hello::Empty) {
                    LaneClient::tcp_routes_bootstrap_empty_hello(routes, cfg, security)
                } else {
                    LaneClient::tcp_routes_bootstrap(routes, cfg, security, credential)
                }
            }
        }
    }
}

pub(super) enum Hello {
    Provided,
    Empty,
}

pub(super) enum TcpTarget {
    Direct,
    Routes(*const syntra_tcp_route_policy_t),
}

impl TcpTarget {
    pub(super) fn optional_policy(policy: *const syntra_tcp_route_policy_t) -> Self {
        if policy.is_null() {
            Self::Direct
        } else {
            Self::Routes(policy)
        }
    }

    // Validate and copy the entire ordered policy before registering a worker.
    unsafe fn copy(self, c: &syntra_managed_config_t) -> AbiResult<TcpPath> {
        let Self::Routes(policy) = self else {
            return Ok(TcpPath::Direct(unsafe { c.dial_address()? }));
        };
        // SAFETY: the caller provides live, initialized arrays with the declared counts.
        unsafe {
            let &syntra_tcp_route_policy_t {
                routes,
                route_count,
                allowlist,
                allowlist_count,
            } = policy.as_ref().ok_or(INVALID)?;
            if c.address.len != 0
                || !(1..=MAX_ROUTES).contains(&route_count)
                || !(1..=MAX_ROUTES).contains(&allowlist_count)
                || routes.is_null()
                || allowlist.is_null()
            {
                return Err(INVALID);
            }
            let allowed = std::slice::from_raw_parts(allowlist, allowlist_count)
                .iter()
                .map(|a| Ok((a.kind, a.decode()?)))
                .collect::<AbiResult<Vec<_>>>()?;
            let routes = std::slice::from_raw_parts(routes, route_count)
                .iter()
                .map(|r| {
                    let endpoint = r.endpoint.decode()?;
                    if !allowed
                        .iter()
                        .any(|(kind, e)| *kind == r.endpoint.kind && *e == endpoint)
                    {
                        return Err(INVALID);
                    }
                    r.decode(endpoint)
                })
                .collect::<AbiResult<Vec<_>>>()?;
            let allowed: Vec<_> = allowed.into_iter().map(|(_, e)| e).collect();
            Ok(TcpPath::Routes(
                TcpRoutes::new(routes, &allowed).map_err(|_| INVALID)?,
            ))
        }
    }
}

/// Admit only the declared mode and hello policy, before adopting recovery callbacks.
pub(super) unsafe fn open_tcp(
    config: *const syntra_managed_config_t,
    target: TcpTarget,
    id: *mut u64,
    required_mode: Option<Mode>,
    hello: Hello,
    recovery: impl FnOnce() -> AbiResult<Option<RecoverySetup>>,
) -> i32 {
    // SAFETY: all foreign reads are synchronous and the output is exclusive.
    unsafe {
        register(id, || {
            let c = config.as_ref().ok_or(INVALID)?;
            let mode = match c.mode {
                1 => Mode::Bootstrap,
                2 => Mode::Returning,
                _ => return Err(INVALID),
            };
            let empty = matches!(hello, Hello::Empty);
            if required_mode.is_some_and(|required| required != mode)
                || (c.credential.len == 0) != empty
            {
                return Err(INVALID);
            }
            let trust = ClientTrust::copy_with_hello(c, mode, Carrier::Tcp, empty)?;
            let path = target.copy(c)?;
            Ok((recovery()?, move |setup| path.open(trust, hello, setup)))
        })
    }
}

/// Start a protected TCP client using only the explicitly allowed paths.
///
/// # Safety
/// See the header for the exclusive output and borrowed array/view contract.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_open_tcp_routes(
    config: *const syntra_managed_config_t,
    policy: *const syntra_tcp_route_policy_t,
    id: *mut u64,
) -> i32 {
    // SAFETY: the caller keeps both policy arrays and their views live through the call.
    unsafe {
        open_tcp(
            config,
            TcpTarget::Routes(policy),
            id,
            None,
            Hello::Provided,
            || Ok(None),
        )
    }
}

/// Start pinned Bootstrap or Returning TCP with an explicitly empty hello.
///
/// # Safety
/// `config` and optional `policy` with its counted arrays and views remain valid
/// for the call; `id` is independently writable. No foreign memory is retained.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_open_tcp_empty_hello(
    config: *const syntra_managed_config_t,
    policy: *const syntra_tcp_route_policy_t,
    id: *mut u64,
) -> i32 {
    unsafe {
        open_tcp(
            config,
            TcpTarget::optional_policy(policy),
            id,
            None,
            Hello::Empty,
            || Ok(None),
        )
    }
}

#[cfg(test)]
#[path = "sdk_routes_tests.rs"]
mod tests;
