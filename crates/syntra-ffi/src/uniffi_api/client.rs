use std::{net::SocketAddr, sync::Arc, time::Duration};

use syntra_core::secure_channel::{Carrier, ClientConfig, Context};
use syntra_net::{pump, tcp};
use syntra_runtime::{elapsed::ElapsedClock, ConnectionConfig, Initiator, ShutdownPhase};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use super::{
    blocking, bounded_wait, elapsed_wait, secret, Cancellation, ChannelMode, TransportError,
    CLOSE_GRACE,
};

/// A pinned TCP dial. `address` is a numeric IP and port; DNS is caller-owned.
#[derive(uniffi::Record)]
pub struct TcpClientConfig {
    pub address: String,
    pub mode: ChannelMode,
    pub scope: String,
    pub server_key_id: u32,
    pub server_public_key: Vec<u8>,
    pub handle: Vec<u8>,
    pub epoch: u64,
    pub authorization_key: Option<Vec<u8>>,
    pub credential: Vec<u8>,
    pub attempt_timeout_ms: u32,
}

/// One authenticated TCP generation. Never reconnects or changes mode.
#[derive(uniffi::Object)]
pub struct TcpClient {
    id: String,
    conn: Initiator,
    handle: Mutex<tcp::ClientHandle>,
}

/// Dial and wait for validated readiness under one attempt budget, including TCP.
#[uniffi::export]
pub fn connect_tcp(
    config: TcpClientConfig,
    cancel: Arc<Cancellation>,
) -> Result<Arc<TcpClient>, TransportError> {
    let mut credential = Zeroizing::new(config.credential);
    let authorization_key = config.authorization_key.map(secret).transpose()?;
    if credential.len() > syntra_core::MAX_CREDENTIAL_BYTES {
        return Err(TransportError::InvalidArgument);
    }
    if (config.mode == ChannelMode::Returning) != authorization_key.is_some() {
        return Err(TransportError::InvalidArgument);
    }
    let addr = config
        .address
        .parse::<SocketAddr>()
        .map_err(|_| TransportError::InvalidArgument)?;
    let attempt_timeout = elapsed_wait(config.attempt_timeout_ms, tcp::DEFAULT_ATTEMPT_TIMEOUT)?;
    let context = Context {
        mode: config.mode.into(),
        carrier: Carrier::Tcp,
        server_key_id: config.server_key_id,
        scope: config.scope.into_bytes(),
        handle: config
            .handle
            .try_into()
            .map_err(|_| TransportError::InvalidArgument)?,
        epoch: config.epoch,
    };
    context
        .encode()
        .map_err(|_| TransportError::InvalidArgument)?;
    let security = ClientConfig {
        context,
        server_public_key: config
            .server_public_key
            .try_into()
            .map_err(|_| TransportError::InvalidArgument)?,
        authorization_key,
    };
    blocking(async move {
        let clock = ElapsedClock::new();
        let budget = pump::EstablishmentBudget::new(clock.clone(), attempt_timeout)?;
        let cutoff = budget.deadline();
        let connect = async move {
            let socket = budget
                .run(tokio::net::TcpStream::connect(addr))
                .await?
                .map_err(pump::Error::from)?;
            socket.set_nodelay(true).map_err(pump::Error::from)?;
            tcp::connect_stream_with_budget(
                socket,
                security,
                std::mem::take(&mut *credential),
                ConnectionConfig::default(),
                tcp::Limits {
                    attempt_timeout,
                    ..Default::default()
                },
                budget,
            )
            .await
            .map_err(TransportError::from)
        };
        let handle = tokio::select! {
            biased;
            _ = clock.sleep_until(cutoff) => return Err(TransportError::DeadlineExceeded),
            _ = cancel.0.cancelled() => return Err(TransportError::Cancelled),
            result = connect => result?,
        };
        Ok(Arc::new(TcpClient {
            id: handle.connection_id.clone(),
            conn: handle.conn.clone(),
            handle: Mutex::new(handle),
        }))
    })
}

/// One receive event with cumulative queue-overflow counters for this generation.
#[derive(uniffi::Record)]
pub struct Notification {
    pub payload: Option<Vec<u8>>,
    pub dropped_count: u64,
    pub dropped_bytes: u64,
}

#[uniffi::export]
impl TcpClient {
    /// Diagnostic server-assigned connection ID, not a credential or host peer ID.
    pub fn connection_id(&self) -> String {
        self.id.clone()
    }

    /// Call one canonical method with opaque payload. Zero uses the upstream
    /// default timeout. Cancellation is advisory after request admission.
    pub fn call(
        &self,
        method: String,
        payload: Vec<u8>,
        timeout_ms: u32,
        cancel: Arc<Cancellation>,
    ) -> Result<Vec<u8>, TransportError> {
        blocking(async {
            Ok(self
                .conn
                .call_cancellable(&method, payload, timeout_ms, &cancel.0)
                .await?)
        })
    }

    /// Wait for a payload or a loss update, with a finite local timeout.
    /// Use one consumer per client and compare counters across calls.
    pub fn next_notification(
        &self,
        timeout_ms: u32,
        cancel: Arc<Cancellation>,
    ) -> Result<Notification, TransportError> {
        let wait = elapsed_wait(timeout_ms, Duration::from_secs(120))?;
        blocking(async {
            let (payload, (dropped_count, dropped_bytes)) =
                bounded_wait(wait, &cancel.0, self.conn.next_notification_with_loss()).await?;
            // Return final cumulative loss even on EOF. Use is_closed alongside
            // a payload-less event to distinguish an observed close from loss.
            Ok(Notification {
                payload,
                dropped_count,
                dropped_bytes,
            })
        })
    }

    /// Snapshot of upstream connection closure, not joined teardown.
    pub fn is_closed(&self) -> bool {
        self.conn.is_closed()
    }

    /// Abort and join transport/runtime. Incomplete shutdown retains the owner.
    pub fn close(&self) -> Result<(), TransportError> {
        blocking(async {
            let mut handle = self.handle.lock().await;
            let transport = handle.shutdown_transport(CLOSE_GRACE).await?;
            let runtime = self.conn.shutdown_report();
            if transport != pump::TransportShutdown::Complete
                || runtime.phase != ShutdownPhase::Complete
            {
                return Err(TransportError::ShutdownIncomplete);
            }
            if runtime.failed_tasks != 0 {
                return Err(TransportError::Internal);
            }
            Ok(())
        })
    }
}
