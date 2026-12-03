//! A loopback SQLite media host for the public Go interop binary.
use super::*;
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering::SeqCst},
};
use syntra_net::{
    media::{Method, ObjectVersion, SqliteMediaHost},
    AuthenticatorFactory,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires SYNTRA_GO_INTEROP built from rust/bridge/go/tests/interop"]
async fn go_media_resumes_and_exports() {
    let dir = std::env::temp_dir().join(format!(
        "syntra-go-media-{}-{:016x}",
        std::process::id(),
        getrandom::u64().unwrap()
    ));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());

    let mut key = ObjectVersion {
        object: [0; 16],
        version: 7,
    };
    key.object[0] = 13;
    let puts = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));
    let host = SqliteMediaHost::open(dir.join("host.db"), "go-interop", {
        let (puts, reads) = (puts.clone(), reads.clone());
        Arc::new(move |_, principal, method, object| {
            if principal.subject != "fixture" || object != key {
                return Err(AuthError::denied());
            }
            // Fixture-only fault: deny the second chunk after the first really
            // succeeded. No application codec or simulated DB.
            let attempts = match method {
                Method::Put => &puts,
                Method::Read => &reads,
                _ => return Ok(()),
            };
            if attempts.fetch_add(1, SeqCst) == 1 {
                return Err(AuthError::denied());
            }
            Ok(())
        })
    })
    .unwrap();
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
    let factory: Arc<dyn AuthenticatorFactory> = Arc::new(
        |_: &VerifiedIdentity| -> Result<Arc<dyn Authenticator>, AuthError> {
            Ok(Arc::new(StaticToken::new(CREDENTIAL.to_vec(), "fixture")))
        },
    );
    let listener = tcp::Listener::bind("127.0.0.1:0", 2).await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    for (phase, expected) in [
        ("upload-partial", (2, 0)),
        ("download-partial", (3, 2)),
        ("download-resume", (3, 4)),
    ] {
        let mut peer = GoPeer::start(&["media", &addr, dir.to_str().unwrap(), phase], &pin);
        let accept = || async {
            tokio::time::timeout(
                Duration::from_secs(10),
                listener.accept(
                    &security,
                    factory.clone(),
                    host.handler(),
                    Default::default(),
                    Default::default(),
                ),
            )
            .await
            .expect("accept Go media peer")
            .unwrap()
        };
        // WaitReady opens interactive; transfer admission opens the media lane.
        let interactive = accept().await;
        let media = accept().await;
        peer.finish();
        assert_eq!((puts.load(SeqCst), reads.load(SeqCst)), expected, "{phase}");
        media.close().await;
        interactive.close().await;
    }
}
