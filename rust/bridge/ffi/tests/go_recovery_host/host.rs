use super::*;
use syntra_core::ErrorCode;
use syntra_runtime::recovery::{
    persistence::{DurableRecord, MemoryRecoveryStore, PersistenceScope, RecoveryPersistence},
    wire_client::{
        Negotiation, RecoveryClient, RecoveryClientError, RecoveryEvent, SubscribeIntent,
    },
};

fn port(peer: &mut GoPeer) -> u16 {
    let mut line = String::new();
    BufReader::new(peer.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    line.trim().parse().expect("recovery listener port")
}

async fn client(
    port: u16,
    pin: [u8; 32],
    credential: &[u8],
    mode: Mode,
) -> syntra_net::ClientHandle {
    let mut context = context();
    context.mode = mode;
    let authorization_key = if mode == Mode::Returning {
        Some(TestEnrollment.lookup(&context).unwrap())
    } else {
        context.handle = [0; 8];
        context.epoch = 0;
        None
    };
    tcp::connect(
        (std::net::Ipv4Addr::LOCALHOST, port),
        ClientConfig {
            context,
            server_public_key: pin,
            authorization_key,
        },
        credential.to_vec(),
        Default::default(),
        Default::default(),
    )
    .await
    .unwrap()
}

fn durable() -> MemoryRecoveryStore {
    // Scoped optimistic store is sufficient to verify native Confirm ordering;
    // this test does not claim client or host crash durability.
    let mut store = MemoryRecoveryStore::new();
    let scope = PersistenceScope::new(b"local".to_vec(), b"stable".to_vec()).unwrap();
    store
        .commit(
            &scope,
            None,
            DurableRecord {
                generation: 7,
                checkpoint: b"a".to_vec(),
                application_state: b"base".to_vec(),
            },
        )
        .unwrap();
    store
}

fn profile(client: &syntra_net::ClientHandle) -> RecoveryClient<MemoryRecoveryStore> {
    RecoveryClient::new(
        client.conn.clone(),
        b"local".to_vec(),
        durable(),
        Default::default(),
    )
    .unwrap()
}

async fn subscribe(c: &mut RecoveryClient<MemoryRecoveryStore>) -> Vec<u8> {
    let sub = c
        .subscribe(
            b"selector".to_vec(),
            b"stable".to_vec(),
            SubscribeIntent::ResumeDurable,
        )
        .await
        .unwrap();
    assert_eq!(sub.restored.unwrap().checkpoint, b"a");
    assert_eq!(sub.response.generation, 7);
    assert_eq!(sub.response.catchup_boundary, b"b");
    sub.response.subscription_handle
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires linked Go fixture SYNTRA_GO_INTEROP"]
async fn rust_recovery_client_to_go_provider() {
    let (key, pin) = generate_server_key().unwrap();
    for mode in ["live", "snapshot", "join"] {
        let mut peer = GoPeer::start(&["recovery-host", mode], key.expose());
        let port = port(&mut peer);
        tokio::time::timeout(Duration::from_secs(8), async {
            if mode == "live" {
                let bootstrap = client(port, pin, &[b'B'; 32], Mode::Bootstrap).await;
                assert!(matches!(profile(&bootstrap).negotiate().await.unwrap(), Negotiation::RecoveryUnavailable));
                bootstrap.close().await;

                let denied = client(port, pin, b"denied recovery", Mode::Returning).await;
                let mut c = profile(&denied);
                assert!(matches!(c.negotiate().await.unwrap(), Negotiation::Confirmed(_)));
                assert!(matches!(c.subscribe(b"selector".to_vec(), b"stable".to_vec(), SubscribeIntent::ResumeDurable).await, Err(RecoveryClientError::Rpc(ErrorCode::PermissionDenied))));
                denied.close().await;
            }
            let wire = client(port, pin, CREDENTIAL, Mode::Returning).await;
            let mut c = profile(&wire);
            assert!(matches!(c.negotiate().await.unwrap(), Negotiation::Confirmed(_)));
            if mode == "join" {
                assert!(c.subscribe(b"selector".to_vec(), b"stable".to_vec(), SubscribeIntent::ResumeDurable).await.is_err());
                wire.close().await;
                return;
            }
            let h = subscribe(&mut c).await;
            if mode == "snapshot" {
                assert_eq!(c.replay_page(&h).await.unwrap_err().code(), ErrorCode::FailedPrecondition);
                assert!(matches!(c.next_event().await.unwrap(), RecoveryEvent::SnapshotRequired { handle } if handle == h));
                let snapshot = c.snapshot_offer(&h).await.unwrap();
                assert_eq!(snapshot.total_pages, 2);
                for index in [1, 0] { c.snapshot_fetch(&h, index).await.unwrap(); }
                let state = c.snapshot_bytes(&h).unwrap();
                assert_eq!(state, b"snapshot-state\0");
                let installed = c.install_and_confirm(&h, state).await.unwrap();
                assert_eq!(installed.generation, 7);
                assert_eq!(installed.boundary_checkpoint, b"b");
            } else {
                c.catch_up(&h).await.unwrap();
                assert!(matches!(c.next_event().await.unwrap(), RecoveryEvent::Batch { batch } if batch.batch_payload == b"replay\0" && batch.result_checkpoint == b"b"));
                c.persist_and_confirm(&h, b"after replay".to_vec()).await.unwrap();
                assert!(matches!(c.next_event().await.unwrap(), RecoveryEvent::CaughtUp { handle } if handle == h));
                peer.0.stdin.as_mut().unwrap().write_all(b"publish\n").unwrap();
                assert!(matches!(c.next_event().await.unwrap(), RecoveryEvent::Batch { batch } if batch.batch_payload == b"live\xff" && batch.result_checkpoint == b"c"));
                c.persist_and_confirm(&h, b"after live".to_vec()).await.unwrap();
                assert_eq!(c.progress(&h).unwrap().peer_acknowledged.as_ref().unwrap().checkpoint, b"c");
            }
            wire.close().await;
        }).await.unwrap_or_else(|_| panic!("native recovery host timed out in {mode}"));
        peer.finish();
    }
}
