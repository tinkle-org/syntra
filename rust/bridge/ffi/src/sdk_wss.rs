//! The Go SDK's fixed TLS policy. The net driver owns the underlying socket,
//! handshake budget, upgrade, Noise and RPCs. No custom verifier crosses C.
use super::{syntra_view_t, AbiResult, INVALID};
use rustls::pki_types::{CertificateDer, DnsName, PrivatePkcs8KeyDer, ServerName};
use std::{io, slice, sync::Arc};
use syntra_net::{
    tls::{
        BoxIo, EarlyData, ProviderTlsStream, TlsAuthority, TlsFuture, TlsMetadata, TlsProvider,
        TlsRole,
    },
    Error,
};

const ALPN: &[u8] = b"http/1.1";
const MAX_CERTS: usize = 16;
const MAX_DER: usize = 64 * 1024;

/// Copy a DNS-only TLS identity, never an HTTP authority or a dial target.
pub(super) unsafe fn authority(name: syntra_view_t, port: u16) -> AbiResult<TlsAuthority> {
    // SAFETY: the foreign caller keeps the counted bytes live until return.
    let name = String::from_utf8(unsafe { name.copy(253)? }).map_err(|_| INVALID)?;
    if name.ends_with('.')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return Err(INVALID);
    }
    DnsName::try_from(name.as_str()).map_err(|_| INVALID)?;
    let authority = TlsAuthority::new(&name, port).map_err(|_| INVALID)?;
    // Reject URL coercion (for example shorthand or non-decimal IP literals).
    if !authority.host().eq_ignore_ascii_case(&name)
        || authority.host().parse::<std::net::IpAddr>().is_ok()
    {
        return Err(INVALID);
    }
    Ok(authority)
}

/// Copy a small explicit nonempty list of DER certificates from C.
unsafe fn certificates(
    views: *const syntra_view_t,
    count: usize,
) -> AbiResult<Vec<CertificateDer<'static>>> {
    if views.is_null() || !(1..=MAX_CERTS).contains(&count) {
        return Err(INVALID);
    }
    // SAFETY: count is bounded; foreign caller supplies an aligned and immutable
    // array of count initialized views and keeps all backing bytes live.
    unsafe { slice::from_raw_parts(views, count) }
        .iter()
        .map(|&view| {
            if view.len == 0 {
                return Err(INVALID);
            }
            Ok(CertificateDer::from(unsafe { view.copy(MAX_DER)? }))
        })
        .collect()
}

/// Build the WebPKI verifier with only the supplied roots. No native root store.
pub(super) unsafe fn client(
    roots: *const syntra_view_t,
    count: usize,
) -> AbiResult<Arc<dyn TlsProvider>> {
    let mut store = rustls::RootCertStore::empty();
    // SAFETY: forwarded array contract; all DER bytes are copied before returning.
    for root in unsafe { certificates(roots, count)? } {
        store.add(root).map_err(|_| INVALID)?;
    }
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .map_err(|_| INVALID)?
    .with_root_certificates(store)
    .with_no_client_auth();
    config.alpn_protocols = vec![ALPN.to_vec()];
    config.enable_early_data = false;
    config.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(Rustls::Client(Arc::new(config))))
}

/// Build immutable TLS 1.3 credentials from a leaf-first chain and PKCS#8 key.
pub(super) unsafe fn server(
    chain: *const syntra_view_t,
    count: usize,
    key: syntra_view_t,
) -> AbiResult<Arc<dyn TlsProvider>> {
    // SAFETY: caller guarantees the counted array and private key view for this call.
    let chain = unsafe { certificates(chain, count)? };
    let builder = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .map_err(|_| INVALID)?
    .with_no_client_auth();
    // ring's key provider zeroizes the owned DER after attempting to load it.
    let key = PrivatePkcs8KeyDer::from(unsafe { key.copy(MAX_DER)? });
    let mut config = builder
        .with_single_cert(chain, key.into())
        .map_err(|_| INVALID)?;
    config.alpn_protocols = vec![ALPN.to_vec()];
    config.max_early_data_size = 0;
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    Ok(Arc::new(Rustls::Server(Arc::new(config))))
}

enum Rustls {
    Client(Arc<rustls::ClientConfig>),
    Server(Arc<rustls::ServerConfig>),
}

fn tls_error(error: io::Error) -> Error {
    if error.get_ref().is_some_and(|e| e.is::<rustls::Error>())
        || matches!(
            error.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput
        )
    {
        Error::Configuration
    } else {
        Error::Io(error)
    }
}

fn metadata(
    authority: TlsAuthority,
    role: TlsRole,
    session: &rustls::CommonState,
    early: bool,
) -> TlsMetadata {
    TlsMetadata {
        authority,
        role,
        protocol_version: session.protocol_version().map(u16::from).unwrap_or(0),
        alpn: session.alpn_protocol().map(<[u8]>::to_vec),
        early_data: if early {
            EarlyData::Enabled
        } else {
            EarlyData::Disabled
        },
    }
}

impl TlsProvider for Rustls {
    fn connect(&self, stream: BoxIo, authority: TlsAuthority) -> TlsFuture<'_> {
        Box::pin(async move {
            let Self::Client(config) = self else {
                return Err(Error::Configuration);
            };
            let name = ServerName::DnsName(
                DnsName::try_from(authority.host().to_owned()).map_err(|_| Error::Configuration)?,
            );
            let stream = tokio_rustls::TlsConnector::from(config.clone())
                .connect(name, stream)
                .await
                .map_err(tls_error)?;
            let session = stream.get_ref().1;
            let proof = metadata(
                authority,
                TlsRole::Client,
                session,
                config.enable_early_data || session.is_early_data_accepted(),
            );
            Ok(ProviderTlsStream::new(Box::new(stream), proof))
        })
    }

    fn accept(&self, stream: BoxIo, authority: TlsAuthority) -> TlsFuture<'_> {
        Box::pin(async move {
            let Self::Server(config) = self else {
                return Err(Error::Configuration);
            };
            let stream = tokio_rustls::TlsAcceptor::from(config.clone())
                .accept(stream)
                .await
                .map_err(tls_error)?;
            let session = stream.get_ref().1;
            if !session
                .server_name()
                .is_some_and(|name| name.eq_ignore_ascii_case(authority.host()))
            {
                return Err(Error::Configuration);
            }
            let proof = metadata(
                authority,
                TlsRole::Server,
                session,
                config.max_early_data_size != 0,
            );
            Ok(ProviderTlsStream::new(Box::new(stream), proof))
        })
    }
}
