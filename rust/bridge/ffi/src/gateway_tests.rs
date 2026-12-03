//! Native peer crossing the same protected gateway and callback ABI used by Go.
use super::super::sdk_server::*;
use super::*;
use crate::production::tests::until;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use syntra_core::secure_channel::{generate_server_key, ClientConfig};
use syntra_net::tcp;

const HELLO: &str = "/gateway.Bootstrap/Hello";
const HOLD: &str = "/gateway.Device/Hold";
const WHO: &str = "/gateway.Device/Who";
const METHODS: &[u8] = b"/gateway.Device/Hold\n/gateway.Device/Who";

fn view(b: &[u8]) -> syntra_view_t {
    syntra_view_t {
        data: b.as_ptr(),
        len: b.len(),
    }
}

// Test-only one callback table; no pointer to test-stack data survives a panic.
static TAKEN: AtomicU64 = AtomicU64::new(0);
static CANCELS: AtomicUsize = AtomicUsize::new(0);
static RELEASES: AtomicUsize = AtomicUsize::new(0);

extern "C" fn start(
    _: usize,
    server: u64,
    token: u64,
    method: syntra_view_t,
    _: syntra_view_t,
) -> usize {
    let mut peer = 0;
    // SAFETY: snapshot the taken token synchronously; start's method view is
    // borrowed only through return. Completion copies its result synchronously.
    unsafe {
        if syntra_sdk_dispatch_peer(server, token, &mut peer) != OK {
            return 0;
        }
        if std::slice::from_raw_parts(method.data, method.len) == HOLD.as_bytes() {
            TAKEN.store(token, Ordering::Release);
            return 2;
        }
        syntra_sdk_complete(server, token, 0, view(&peer.to_be_bytes()));
    }
    1
}
extern "C" fn finish(cookie: usize) {
    if cookie == 2 {
        CANCELS.fetch_add(1, Ordering::Release);
    }
}
extern "C" fn release(_: usize) {
    RELEASES.fetch_add(1, Ordering::Release);
}
extern "C" fn stop_wait(_: usize) -> i32 {
    -21
}

fn context(id: u64) -> Context {
    Context {
        mode: if id == 0 {
            Mode::Bootstrap
        } else {
            Mode::Returning
        },
        carrier: Carrier::Tcp,
        scope: b"gateway".to_vec(),
        server_key_id: 7,
        handle: id.to_be_bytes(),
        epoch: u64::from(id != 0),
    }
}

async fn dial(
    port: u16,
    pin: [u8; 32],
    id: u64,
    ak: u8,
    credential: &[u8],
) -> Result<tcp::ClientHandle, tcp::Error> {
    tcp::connect(
        (std::net::Ipv4Addr::LOCALHOST, port),
        ClientConfig {
            context: context(id),
            server_public_key: pin,
            authorization_key: (id != 0).then(|| Secret32::new([ak; 32])),
        },
        credential.to_vec(),
        Default::default(),
        Default::default(),
    )
    .await
}

fn add(server: u64, id: u64, ak: u8) -> i32 {
    // SAFETY: all counted views remain live and immutable during the call.
    unsafe {
        syntra_sdk_add_peer(
            server,
            view(b"gateway"),
            7,
            view(&id.to_be_bytes()),
            1,
            view(&[ak; 32]),
            view(&[ak]),
        )
    }
}

fn config(key: &[u8; 32]) -> syntra_gateway_config_t {
    syntra_gateway_config_t {
        address: view(b"127.0.0.1:0"),
        scope: view(b"gateway"),
        private_key: view(key),
        bootstrap_credential: view(&[3; 32]),
        bootstrap_methods: view(HELLO.as_bytes()),
        returning_methods: view(METHODS),
        server_key_id: 7,
    }
}

#[test]
fn gateway_native_peers_selective_revoke_retains_taken_lease() {
    let (key, pin) = generate_server_key().unwrap();
    let mut cfg = config(key.expose());
    cfg.returning_methods = view(HELLO.as_bytes());
    let (mut server, mut port) = (99, 99);
    let open = |config: &syntra_gateway_config_t, server: &mut u64, port: &mut u16| unsafe {
        syntra_sdk_gateway(
            config,
            0,
            Some(start),
            Some(finish),
            Some(release),
            server,
            port,
        )
    };
    assert_eq!(open(&cfg, &mut server, &mut port), INVALID); // overlapping methods
    assert_eq!((server, port), (0, 0));
    cfg.returning_methods = view(METHODS);
    assert_eq!(open(&cfg, &mut server, &mut port), OK);
    assert_eq!(add(server, 1, 11), OK);
    assert_eq!(add(server, 1, 12), INVALID); // handle reuse
    assert_eq!(add(server, 2, 11), INVALID); // same AK
    assert_eq!(add(server, 2, 22), OK);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        assert!(dial(port, generate_server_key().unwrap().1, 0, 0, &[3; 32])
            .await
            .is_err());
        assert!(dial(port, pin, 0, 0, &[4; 32]).await.is_err());
        assert!(dial(port, pin, 1, 22, &[11]).await.is_err()); // swapped AK
        assert!(dial(port, pin, 1, 11, &[22]).await.is_err()); // swapped hello
        let boot = dial(port, pin, 0, 0, &[3; 32]).await.unwrap();
        assert_eq!(
            boot.conn.call(HELLO, vec![], 2000).await.unwrap(),
            0u64.to_be_bytes()
        );
        assert!(boot.conn.call(WHO, vec![], 2000).await.is_err());
        boot.close().await;
        let a = dial(port, pin, 1, 11, &[11]).await.unwrap();
        let b = dial(port, pin, 2, 22, &[22]).await.unwrap();
        assert!(a.conn.call(HELLO, vec![], 2000).await.is_err());
        let conn = a.conn.clone();
        let hold = tokio::spawn(async move { conn.call(HOLD, vec![], 10000).await });
        until(|| (TAKEN.load(Ordering::Acquire) != 0).then_some(()));
        assert_eq!(
            unsafe { syntra_sdk_revoke_peer(server, view(&1u64.to_be_bytes())) },
            OK
        );
        until(|| (CANCELS.load(Ordering::Acquire) == 1).then_some(()));
        assert_eq!(add(server, 1, 11), INVALID); // tombstone
        assert!(dial(port, pin, 1, 11, &[11]).await.is_err());
        assert!(tokio::time::timeout(Duration::from_secs(3), hold)
            .await
            .unwrap()
            .unwrap()
            .is_err());
        // The client observes transport retirement without having to close it.
        until(|| a.conn.is_closed().then_some(()));
        assert_eq!(
            b.conn.call(WHO, vec![], 2000).await.unwrap(),
            2u64.to_be_bytes()
        );
        a.close().await;
        b.close().await;
    });
    for id in 3..=32 {
        assert_eq!(add(server, id, id as u8 + 32), OK);
    }
    assert_eq!(add(server, 33, 100), BUSY); // includes the revoked handle

    // Transport loss and cookie cancellation are not execution acknowledgements.
    assert_eq!(
        unsafe { syntra_sdk_server_close(server, 0, Some(stop_wait)) },
        -21
    );
    assert_eq!(RELEASES.load(Ordering::Acquire), 0);
    assert_eq!(
        unsafe { syntra_sdk_complete(server, TAKEN.load(Ordering::Acquire), 0, view(&[])) },
        STALE
    );
    until(|| (unsafe { syntra_sdk_server_close(server, 0, Some(stop_wait)) } == OK).then_some(()));
    assert_eq!(RELEASES.load(Ordering::Acquire), 1);
    assert_eq!(CANCELS.load(Ordering::Acquire), 1);
}

#[test]
fn gateway_counts_queued_and_taken_calls_across_connections_of_each_peer() {
    use syntra_core::ErrorCode;
    use syntra_runtime::{CancelToken, HandlerOutcome};

    let (key, pin) = generate_server_key().unwrap();
    // SAFETY: config views borrow static data or the key, live through bind.
    let (mut listener, port) = unsafe { Control::bind_fenced(&config(key.expose())) }.unwrap();
    let gateway = listener.gateway.as_ref().unwrap();
    for (id, ak) in [(1, 11), (2, 22)] {
        assert_eq!(
            gateway.add(context(id), Secret32::new([ak; 32]), vec![ak]),
            Ok(OK)
        );
    }
    // Step take/ack explicitly so queued and delivered work coexist without timing a callback.
    listener.cleanup_queue().closed = false;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let submit = |client: &tcp::ClientHandle, method: &'static str, cancel: CancelToken| {
            let conn = client.conn.clone();
            tokio::spawn(async move { conn.call_cancellable(method, vec![], 10000, &cancel).await })
        };
        let take = || {
            until(|| match listener.take() {
                Err(crate::production::EMPTY) => None,
                next => Some(next.unwrap().0),
            })
        };
        let ack = |t| {
            listener
                .cleanup_queue()
                .complete(t, HandlerOutcome::Payload(vec![]))
        };
        let mut taken = vec![];
        let mut pending = vec![];
        let mut clients = vec![];
        for (id, ak, credential, method) in [(0, 0, &[3; 32][..], HELLO), (1, 11, &[11][..], HOLD)]
        {
            let client = dial(port, pin, id, ak, credential).await.unwrap();
            let sibling = dial(port, pin, id, ak, credential).await.unwrap();
            let cancel = CancelToken::new();
            let first = submit(&client, method, cancel.clone());
            let first_token = take();
            for _ in 1..GATEWAY_PEER_LIMIT {
                pending.push(submit(&client, method, CancelToken::new()));
            }
            until(|| (listener.cleanup_queue().slots.len() == pending.len() + 1).then_some(()));
            cancel.cancel();
            assert_eq!(
                first.await.unwrap().unwrap_err().code(),
                ErrorCode::Cancelled
            );
            until(|| {
                listener.cleanup_queue().slots[&first_token]
                    .cancelled()
                    .then_some(())
            });

            // One cancelled but unacknowledged handler plus the queued calls fill this group.
            let error = sibling.conn.call(method, vec![], 2000).await.unwrap_err();
            assert_eq!(error.code(), ErrorCode::ResourceExhausted);
            assert!(matches!(ack(first_token), Ok(OK | STALE)));
            pending.push(submit(&sibling, method, CancelToken::new()));
            taken.extend((0..GATEWAY_PEER_LIMIT).map(|_| take()));
            clients.extend([client, sibling]);
        }
        // Neither slow group has acknowledged its remaining work. A different handle still runs.
        let b = dial(port, pin, 2, 22, &[22]).await.unwrap();
        let independent = submit(&b, WHO, CancelToken::new());
        assert_eq!(ack(take()), Ok(OK));
        independent.await.unwrap().unwrap();
        for token in taken {
            assert_eq!(ack(token), Ok(OK));
        }
        for job in pending {
            job.await.unwrap().unwrap();
        }
        for client in clients {
            client.close().await;
        }
        b.close().await;
    });
    until(|| (listener.poll_close().unwrap() == OK).then_some(()));
}
