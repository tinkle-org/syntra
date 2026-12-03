//! Linked Go SDK versus native Rust WebSocket APIs over real loopback sockets.
#![cfg(all(feature = "tls-rustls", target_os = "linux", target_env = "gnu"))]

use rustls::pki_types::PrivatePkcs8KeyDer;
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use syntra_core::secure_channel::{
    generate_server_key, Carrier, ClientConfig, Context, Error, KeyStore, Mode, Secret32,
    ServerConfig, VerifiedIdentity,
};
use syntra_net::{pump::TransportShutdown, websocket as ws};
use syntra_runtime::{AuthError, Authenticator, FnHandler, HandlerOutcome, StaticToken};
use tokio::net::TcpListener;

const METHOD: &str = "/interop.Service/Exchange";
const REQUEST: &[u8] = b"request\0\xff";
const REPLY: &[u8] = b"reply\xff\0";
const CREDENTIAL: &[u8] = b"fixture\0caller";

fn context(secure: bool) -> Context {
    Context {
        mode: Mode::Returning,
        carrier: if secure {
            Carrier::SecureWebSocket
        } else {
            Carrier::WebSocket
        },
        server_key_id: 17,
        scope: b"go-interop".to_vec(),
        handle: [42, 0, 0, 0, 0, 0, 0, 0],
        epoch: 3,
    }
}

struct Enrollment(bool);
impl KeyStore for Enrollment {
    fn lookup(&self, ctx: &Context) -> Result<Secret32, Error> {
        if ctx != &context(self.0) {
            return Err(Error::Authentication);
        }
        let mut key = [0; 32];
        key[0] = 91;
        Ok(Secret32::new(key))
    }
}

struct GoPeer(Child);
impl GoPeer {
    fn start(args: &[&str], key: &[u8; 32], tls: &[&[u8]]) -> Self {
        let exe = std::env::var_os("SYNTRA_GO_INTEROP").expect("supply the linked Go fixture");
        let mut peer = Self(
            Command::new("timeout")
                .args(["--kill-after=1s", "20s"])
                .arg(exe)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let input = peer.0.stdin.as_mut().unwrap();
        input.write_all(key).unwrap();
        for der in tls {
            input
                .write_all(&u32::try_from(der.len()).unwrap().to_be_bytes())
                .unwrap();
            input.write_all(der).unwrap();
        }
        peer
    }

    fn finish(&mut self) {
        let status = self.0.wait().unwrap();
        assert!(status.success(), "Go peer: {status}");
    }
}

impl Drop for GoPeer {
    fn drop(&mut self) {
        let _ = self.0.wait();
    }
}

fn certificate() -> rcgen::CertifiedKey<rcgen::KeyPair> {
    rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap()
}

async fn go_client(secure: bool) {
    let (private_key, pin) = generate_server_key().unwrap();
    let ctx = context(secure);
    let security = ServerConfig {
        mode: ctx.mode,
        carrier: ctx.carrier,
        server_key_id: ctx.server_key_id,
        scope: ctx.scope.clone(),
        private_key,
        store: Some(Arc::new(Enrollment(secure))),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let cert = secure.then(certificate);
    let mut peer = if let Some(cert) = &cert {
        GoPeer::start(&["wss-client", &address], &pin, &[cert.cert.der()])
    } else {
        GoPeer::start(&["ws-client", &address], &pin, &[])
    };
    let factory = Arc::new(
        |_: &VerifiedIdentity| -> Result<Arc<dyn Authenticator>, AuthError> {
            Ok(Arc::new(StaticToken::new(CREDENTIAL.to_vec(), "fixture")))
        },
    );
    let received = Arc::new(AtomicBool::new(false));
    let observed = received.clone();
    let handler = Arc::new(FnHandler(move |method: String, payload: Vec<u8>, _| {
        assert_eq!(method, METHOD);
        assert_eq!(payload, REQUEST);
        observed.store(true, Ordering::Relaxed);
        async { HandlerOutcome::Payload(REPLY.to_vec()) }
    }));
    let mut host = tokio::time::timeout(Duration::from_secs(10), async {
        if let Some(cert) = &cert {
            let tls = ws::TlsServerSettings::new(
                vec![cert.cert.der().clone()],
                PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
            )
            .unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            ws::accept_tls_stream(
                stream,
                &tls,
                &security,
                factory,
                handler,
                Default::default(),
                Default::default(),
            )
            .await
        } else {
            ws::accept(
                &listener,
                &security,
                factory,
                handler,
                Default::default(),
                Default::default(),
            )
            .await
        }
    })
    .await
    .expect("accept Go client")
    .unwrap();
    assert_eq!(host.identity.context(), &ctx);
    peer.finish();
    assert!(received.load(Ordering::Relaxed), "no Go request");
    assert_eq!(
        host.shutdown_transport(Duration::from_secs(3))
            .await
            .unwrap(),
        TransportShutdown::Complete
    );
}

async fn rust_client(secure: bool) {
    let (private_key, pin) = generate_server_key().unwrap();
    let cert = secure.then(certificate);
    let mut peer = if let Some(cert) = &cert {
        let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
        GoPeer::start(
            &["wss-server"],
            private_key.expose(),
            &[cert.cert.der(), key.secret_pkcs8_der()],
        )
    } else {
        GoPeer::start(&["ws-server"], private_key.expose(), &[])
    };
    let mut line = String::new();
    BufReader::new(peer.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let port: u16 = line.trim().parse().expect("Go listener's bound port");
    let ctx = context(secure);
    let security = ClientConfig {
        authorization_key: Some(Enrollment(secure).lookup(&ctx).unwrap()),
        context: ctx,
        server_public_key: pin,
    };
    let limits = ws::Limits {
        attempt_timeout: Duration::from_secs(5),
        ..Default::default()
    };
    let mut client = if let Some(cert) = &cert {
        let url = format!("wss://localhost:{port}{}", ws::ENDPOINT_PATH);
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.cert.der().clone()).unwrap();
        ws::connect_with_roots(
            &url,
            roots,
            security,
            CREDENTIAL.to_vec(),
            Default::default(),
            limits,
        )
        .await
    } else {
        let url = format!("ws://127.0.0.1:{port}{}", ws::ENDPOINT_PATH);
        ws::connect(
            &url,
            security,
            CREDENTIAL.to_vec(),
            Default::default(),
            limits,
        )
        .await
    }
    .unwrap();
    assert_eq!(
        client
            .conn
            .call(METHOD, REQUEST.to_vec(), 5000)
            .await
            .unwrap(),
        REPLY
    );
    assert_eq!(
        client
            .shutdown_transport(Duration::from_secs(3))
            .await
            .unwrap(),
        TransportShutdown::Complete
    );
    peer.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires SYNTRA_GO_INTEROP built with the go-wss archive"]
async fn go_client_to_native_rust_ws() {
    go_client(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires SYNTRA_GO_INTEROP built with the go-wss archive"]
async fn native_rust_client_to_go_ws() {
    rust_client(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires SYNTRA_GO_INTEROP built with the go-wss archive"]
async fn go_client_to_native_rust_wss() {
    go_client(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires SYNTRA_GO_INTEROP built with the go-wss archive"]
async fn native_rust_client_to_go_wss() {
    rust_client(true).await;
}
