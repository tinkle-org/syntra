//! Returning-only media routes. An immutable Go grant table is consulted by
//! SqliteMediaHost inside its own transactions; wire IDs never name a caller.
use super::sdk_server::{register, Release, Start};
use super::*;
use std::path::PathBuf;
use syntra_net::media::MediaHandler;
use syntra_runtime::{HandlerFut, HandlerOutcome, RequestContext};

pub(super) const ROUTE_COUNT: usize = 7;
const MAX_GRANTS: usize = 1024;
const READ: u8 = 1;
const UPLOAD: u8 = 2;

type Grants = BTreeMap<String, BTreeMap<([u8; 16], u64), u8>>;

pub(super) struct Config {
    #[cfg_attr(not(unix), allow(dead_code))]
    directory: PathBuf,
    #[cfg_attr(not(unix), allow(dead_code))]
    grants: Grants,
}

impl Config {
    fn parse(directory: Vec<u8>, mut raw: &[u8]) -> AbiResult<Self> {
        let directory = String::from_utf8(directory).map_err(|_| INVALID)?;
        let path = PathBuf::from(&directory);
        if !path.is_absolute() || directory.contains('\0') || raw.is_empty() {
            return Err(INVALID);
        }
        let mut grants = Grants::new();
        for _ in 0..MAX_GRANTS {
            let (size, rest) = raw.split_first_chunk::<2>().ok_or(INVALID)?;
            let size = usize::from(u16::from_be_bytes(*size));
            if !(1..=MAX_PRINCIPAL).contains(&size) {
                return Err(INVALID);
            }
            let (subject, rest) = rest.split_at_checked(size).ok_or(INVALID)?;
            let subject = std::str::from_utf8(subject).map_err(|_| INVALID)?;
            let (object, rest) = rest.split_first_chunk::<16>().ok_or(INVALID)?;
            let (version, rest) = rest.split_first_chunk::<8>().ok_or(INVALID)?;
            let version = u64::from_be_bytes(*version);
            let (&access, rest) = rest.split_first().ok_or(INVALID)?;
            if subject == "anonymous"
                || version == 0
                || access == 0
                || access & !(READ | UPLOAD) != 0
                || grants
                    .entry(subject.to_owned())
                    .or_default()
                    .insert((*object, version), access)
                    .is_some()
            {
                return Err(INVALID);
            }
            if rest.is_empty() {
                return Ok(Self {
                    directory: path,
                    grants,
                });
            }
            raw = rest;
        }
        Err(INVALID)
    }

    #[cfg(unix)]
    pub(super) fn open(self, scope: &str) -> AbiResult<Arc<SqliteMediaHost>> {
        use std::{
            fs,
            io::ErrorKind,
            os::unix::fs::{MetadataExt, OpenOptionsExt},
        };

        // Provisioning is trusted: nobody else may replace this directory, its
        // ancestors or its contents while the listener owns it.
        let directory = self.directory.canonicalize().map_err(|_| INVALID)?;
        let meta = directory.metadata().map_err(|_| INVALID)?;
        if !meta.is_dir() || meta.mode() & 0o077 != 0 {
            return Err(INVALID);
        }
        let verify_file = |name| match fs::symlink_metadata(directory.join(name)) {
            Ok(meta) if meta.is_file() && meta.nlink() == 1 => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            _ => Err(INVALID),
        };
        verify_file("syntra-media.lock")?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(directory.join("syntra-media.lock"))
            .map_err(|_| INTERNAL)?;
        lock.try_lock().map_err(|error| match error {
            fs::TryLockError::WouldBlock => BUSY,
            fs::TryLockError::Error(_) => INTERNAL,
        })?;
        for name in [
            "syntra-media.sqlite3",
            "syntra-media.sqlite3-wal",
            "syntra-media.sqlite3-shm",
            "syntra-media.sqlite3-journal",
        ] {
            verify_file(name)?;
        }
        let grants = self.grants;
        SqliteMediaHost::open(
            directory.join("syntra-media.sqlite3"),
            scope,
            Arc::new(move |_, principal, method, key| {
                let _held = &lock; // retain exclusive listener ownership through worker teardown
                let required = match method {
                    MediaMethod::Describe | MediaMethod::Read => READ,
                    MediaMethod::Query
                    | MediaMethod::Begin
                    | MediaMethod::Put
                    | MediaMethod::Finalize
                    | MediaMethod::Abort => UPLOAD,
                };
                grants
                    .get(&principal.subject)
                    .and_then(|keys| keys.get(&(key.object, key.version)))
                    .filter(|&&access| access & required != 0)
                    .map(|_| ())
                    .ok_or_else(AuthError::denied)
            }),
        )
        .map_err(|_| INTERNAL)
    }

    #[cfg(not(unix))]
    pub(super) fn open(self, _: &str) -> AbiResult<Arc<SqliteMediaHost>> {
        Err(INVALID)
    }
}

pub(super) struct Routes {
    pub(super) ordinary: ForeignHandler<Arc<Binding>>,
    pub(super) media: Arc<MediaHandler>,
}

impl Routes {
    fn target(&self, method: &str) -> &dyn Handler {
        if MediaMethod::from_path(method).is_some() {
            self.media.as_ref()
        } else {
            &self.ordinary
        }
    }
}

impl Handler for Routes {
    fn authorize(&self, principal: &Principal, method: &str) -> Result<(), AuthError> {
        self.target(method).authorize(principal, method)
    }

    fn handle(&self, _: String, _: Vec<u8>, _: CancelToken) -> HandlerFut {
        Box::pin(async {
            HandlerOutcome::error(
                syntra_core::ErrorCode::PermissionDenied,
                "admitted context required",
            )
        })
    }

    fn handle_with_context(
        &self,
        method: String,
        payload: Vec<u8>,
        cancel: CancelToken,
        lease: ExecutionLease,
        context: RequestContext,
    ) -> HandlerFut {
        self.target(&method)
            .handle_with_context(method, payload, cancel, lease, context)
    }
}

/// Bind a protected TCP provider gateway with an exclusive local media store.
///
/// # Safety
/// Config and counted views remain live and immutable through this call. ID
/// and port are aligned, disjoint writable outputs. On success the callback
/// cookie transfers to the dispatcher under the provider gateway contract.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn syntra_sdk_provider_gateway_media(
    config: *const syntra_provider_gateway_config_t,
    directory: syntra_view_t,
    grants: syntra_view_t,
    handlers: usize,
    start: Option<Start>,
    finish_cookie: Option<Release>,
    drop_owner: Option<Release>,
    id: *mut u64,
    port: *mut u16,
) -> i32 {
    // SAFETY: register validates outputs and callbacks before invoking the bind
    // closure. It copies both bounded views; no caller pointer enters a worker.
    unsafe {
        register(
            || {
                let media = Config::from_views(directory, grants)?;
                Control::bind(config, None, Some(media), 0, 0)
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

impl Config {
    /// SAFETY: Both views must be immutable and live for the duration of this copy.
    pub(super) unsafe fn from_views(
        directory: syntra_view_t,
        grants: syntra_view_t,
    ) -> AbiResult<Self> {
        unsafe {
            Self::parse(
                directory.copy(4096)?,
                &grants.copy(MAX_GRANTS * (27 + MAX_PRINCIPAL))?,
            )
        }
    }
}
