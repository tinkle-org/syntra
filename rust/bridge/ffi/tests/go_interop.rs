//! Go SDK/ABI round trips against the native TCP API, not an independent protocol implementation.
#![cfg(all(feature = "go-tcp", target_os = "linux", target_env = "gnu"))]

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
use syntra_net::tcp;
use syntra_runtime::{
    AuthError, Authenticator, CancelToken, Handler, HandlerFut, HandlerOutcome, Principal,
    StaticToken,
};

#[path = "managed_fixture/history.rs"]
#[allow(dead_code)] // Reuses only the fixed history, not the managed-media fixture controls.
mod recovery_history;

#[path = "go_recovery_host/host.rs"]
mod recovery_host;

#[path = "go_media/host.rs"]
mod media;

#[path = "go_public_status/host.rs"]
mod public_status;

const METHOD: &str = "/interop.Service/Exchange";
const REQUEST: &[u8] = b"request\0\xff";
const RESPONSE: &[u8] = b"reply\xff\0";
const CREDENTIAL: &[u8] = b"fixture\0caller";

fn context() -> Context {
    Context {
        mode: Mode::Returning,
        carrier: Carrier::Tcp,
        server_key_id: 17,
        scope: b"go-interop".to_vec(),
        handle: [42, 0, 0, 0, 0, 0, 0, 0],
        epoch: 3,
    }
}

struct TestEnrollment;
impl KeyStore for TestEnrollment {
    fn lookup(&self, ctx: &Context) -> Result<Secret32, Error> {
        if ctx != &context() {
            return Err(Error::Authentication);
        }
        let mut key = [0; 32];
        key[0] = 91;
        Ok(Secret32::new(key))
    }
}

#[derive(Default)]
struct Exchange {
    received: AtomicBool,
}
impl Handler for Exchange {
    fn authorize(&self, principal: &Principal, method: &str) -> Result<(), AuthError> {
        if principal.subject == "fixture" && method == METHOD {
            Ok(())
        } else {
            Err(AuthError::denied())
        }
    }

    fn handle(&self, method: String, payload: Vec<u8>, _: CancelToken) -> HandlerFut {
        assert_eq!(method, METHOD);
        assert_eq!(payload, REQUEST);
        self.received.store(true, Ordering::Relaxed);
        Box::pin(async { HandlerOutcome::Payload(RESPONSE.to_vec()) })
    }
}

struct GoPeer(Child);
impl GoPeer {
    fn start(args: &[&str], key: &[u8; 32]) -> Self {
        let exe = std::env::var_os("SYNTRA_GO_INTEROP").expect("supply the linked Go fixture");
        // Bound pipe reads and process waits even if the fixture stalls before Go main.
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
        peer.0.stdin.as_mut().unwrap().write_all(key).unwrap();
        peer
    }

    fn finish(&mut self) {
        let status = self.0.wait().unwrap(); // also closes stdin, releasing the Go server
        assert!(status.success(), "Go peer: {status}");
    }
}

impl Drop for GoPeer {
    fn drop(&mut self) {
        let _ = self.0.wait(); // close stdin and reap on assertion failure too
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires SYNTRA_GO_INTEROP built from rust/bridge/go/tests/interop"]
async fn go_client_to_rust_listener() {
    let (private_key, pin) = generate_server_key().unwrap();
    let ctx = context();
    let security = ServerConfig {
        mode: ctx.mode,
        carrier: ctx.carrier,
        server_key_id: ctx.server_key_id,
        scope: ctx.scope,
        private_key,
        store: Some(Arc::new(TestEnrollment)),
    };
    let listener = tcp::Listener::bind("127.0.0.1:0", 1).await.unwrap();
    let mut peer = GoPeer::start(
        &["client", &listener.local_addr().unwrap().to_string()],
        &pin,
    );
    let handler = Arc::new(Exchange::default());
    let accept = listener.accept(
        &security,
        Arc::new(
            |_: &VerifiedIdentity| -> Result<Arc<dyn Authenticator>, AuthError> {
                Ok(Arc::new(StaticToken::new(CREDENTIAL.to_vec(), "fixture")))
            },
        ),
        handler.clone(),
        Default::default(),
        Default::default(),
    );
    let host = tokio::time::timeout(Duration::from_secs(10), accept)
        .await
        .expect("accept Go client")
        .unwrap();
    assert_eq!(host.identity.context(), &context());
    peer.finish();
    assert!(handler.received.load(Ordering::Relaxed), "no Go request");
    host.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires SYNTRA_GO_INTEROP built from rust/bridge/go/tests/interop"]
async fn go_recovery_restarts_and_joins() {
    use syntra_net::RecoveryAuthenticatorFactory;
    use syntra_runtime::recovery::wire::RecoveryService;

    let (private_key, pin) = generate_server_key().unwrap();
    let ctx = context();
    let security = ServerConfig {
        mode: ctx.mode,
        carrier: ctx.carrier,
        server_key_id: ctx.server_key_id,
        scope: ctx.scope,
        private_key,
        store: Some(Arc::new(TestEnrollment)),
    };
    let listener = tcp::Listener::bind("127.0.0.1:0", 1).await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let dir = std::env::temp_dir().join(format!(
        "syntra-go-recovery-{}-{:016x}",
        std::process::id(),
        getrandom::u64().unwrap()
    ));
    std::fs::create_dir(&dir).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let file = dir.join("record.json");
    let history = Arc::new(recovery_history::History::default());
    history.published.store(true, Ordering::SeqCst);
    struct FixtureEmptyHello;
    impl Authenticator for FixtureEmptyHello {
        fn authenticate(&self, credential: &[u8]) -> Result<Principal, AuthError> {
            if !credential.is_empty() {
                return Err(AuthError::unauthenticated());
            }
            Ok(Principal::new("update-caller"))
        }
    }
    // Each invocation is a separate Go process; restart never reseeds the file.
    for mode in [
        "normal",
        "restart",
        "uncertain",
        "restart",
        "oversize",
        "join",
        "join-commit",
        "restart",
        "empty-direct",
        "empty-routed",
    ] {
        let empty = mode.starts_with("empty-");
        let factory = Arc::new(RecoveryAuthenticatorFactory::new(
            move |_: &VerifiedIdentity| -> Result<Arc<dyn Authenticator>, AuthError> {
                if empty {
                    return Ok(Arc::new(FixtureEmptyHello));
                }
                Ok(Arc::new(StaticToken::new(
                    CREDENTIAL.to_vec(),
                    "update-caller",
                )))
            },
            RecoveryService::new(history.clone(), Default::default()).unwrap(),
        ));
        let prior = history.confirmations.load(Ordering::SeqCst);
        let mut peer = GoPeer::start(&["recovery", &addr, file.to_str().unwrap(), mode], &pin);
        let host = tokio::time::timeout(
            Duration::from_secs(10),
            listener.accept(
                &security,
                factory.clone(),
                Arc::new(Exchange::default()),
                Default::default(),
                Default::default(),
            ),
        )
        .await
        .expect("accept Go recovery client")
        .unwrap();
        peer.finish();
        host.close().await;
        let confirmations = history.confirmations.load(Ordering::SeqCst) - prior;
        // Successful duplicate retries may recheck authorization. Neither an
        // uncertain write nor a commit joined only after Shutdown may confirm.
        assert_eq!(confirmations > 0, mode == "normal" || empty, "mode {mode}");
    }
}

#[tokio::test]
#[ignore = "requires SYNTRA_GO_INTEROP built from rust/bridge/go/tests/interop"]
async fn rust_client_to_go_server() {
    let (private_key, pin) = generate_server_key().unwrap();
    let mut peer = GoPeer::start(&["server"], private_key.expose());
    let mut line = String::new();
    BufReader::new(peer.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let port: u16 = line.trim().parse().expect("Go listener's bound port");
    let ctx = context();
    let client = tcp::connect(
        (std::net::Ipv4Addr::LOCALHOST, port),
        ClientConfig {
            authorization_key: Some(TestEnrollment.lookup(&ctx).unwrap()),
            context: ctx,
            server_public_key: pin,
        },
        CREDENTIAL.to_vec(),
        Default::default(),
        Default::default(),
    )
    .await
    .unwrap();
    let reply = client
        .conn
        .call(METHOD, REQUEST.to_vec(), 5000)
        .await
        .unwrap();
    assert_eq!(reply, RESPONSE);
    client.close().await;
    peer.finish();
}
