use super::super::tests::{bootstrap, call, close, config, echo_fixture, ready, view, Ctx, METHOD};
use super::*;
use syntra_core::secure_channel::{generate_server_key, VerifiedIdentity};
use syntra_runtime::{AuthError, Authenticator, StaticToken};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

fn direct(address: &str) -> syntra_tcp_endpoint_t {
    syntra_tcp_endpoint_t {
        kind: DIRECT,
        address: view(address.as_bytes()),
        target_host: view(b""),
        target_port: 0,
    }
}

fn route(endpoint: syntra_tcp_endpoint_t, auth: bool) -> syntra_tcp_route_t {
    syntra_tcp_route_t {
        endpoint,
        proxy_username: view(if auth { b"user" } else { b"" }),
        proxy_password: view(if auth { b"pass" } else { b"" }),
    }
}

fn open(
    c: &syntra_managed_config_t,
    routes: &[syntra_tcp_route_t],
    allowed: &[syntra_tcp_endpoint_t],
) -> (i32, u64) {
    let policy = syntra_tcp_route_policy_t {
        routes: routes.as_ptr(),
        route_count: routes.len(),
        allowlist: allowed.as_ptr(),
        allowlist_count: allowed.len(),
    };
    let mut id = 99;
    let rc = unsafe { syntra_sdk_open_tcp_routes(c, &policy, &mut id) };
    (rc, id)
}

#[test]
fn rejects_missing_or_mismatched_allowlist_before_registration() {
    let c = config("", &[1; 32]);
    let proxy = |kind, target_port| syntra_tcp_endpoint_t {
        kind,
        target_port,
        target_host: view(b"fixture.invalid"),
        address: view(b"127.0.0.1:1"),
    };
    let routes = [route(proxy(SOCKS5, 123), true)];
    for allowed in [
        vec![],
        vec![proxy(HTTP_CONNECT, 123)],
        vec![proxy(SOCKS5, 124)],
        vec![proxy(SOCKS5, 123), direct("[::ffff:0.0.0.0]:123")],
        vec![direct("127.0.0.1:1")],
    ] {
        assert_eq!(open(&c, &routes, &allowed), (INVALID, 0));
    }
}

// The proxy only maps one test hostname to one bound loopback socket. No
// network access (including DNS) is derived from the received request.
async fn proxy_hop(stream: &mut TcpStream, kind: u32, target_port: u16, deny: bool) {
    if kind == SOCKS5 {
        let mut greeting = [0; 3];
        stream.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 1, 2]);
        stream.write_all(&[5, 2]).await.unwrap();
        let mut auth = [0; 11];
        stream.read_exact(&mut auth).await.unwrap();
        assert_eq!(&auth, b"\x01\x04user\x04pass");
        stream.write_all(&[1, 0]).await.unwrap();
        let mut request = [0; 22];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(&request[..20], b"\x05\x01\x00\x03\x0ffixture.invalid");
        assert_eq!(&request[20..], &target_port.to_be_bytes());
        stream
            .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
            .await
            .unwrap();
    } else {
        let expected = format!("CONNECT fixture.invalid:{target_port} HTTP/1.1\r\nHost: fixture.invalid:{target_port}\r\nProxy-Authorization: Basic dXNlcjpwYXNz\r\n\r\n");
        let mut received = vec![0; expected.len()];
        stream.read_exact(&mut received).await.unwrap();
        assert_eq!(received, expected.as_bytes());
        let reply: &[u8] = if deny {
            b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n"
        } else {
            b"HTTP/1.1 200 Connection Established\r\n\r\n"
        };
        stream.write_all(reply).await.unwrap();
    }
}

#[test]
fn authenticated_proxy_routes_reach_the_pinned_tcp_peer() {
    for kind in [SOCKS5, HTTP_CONNECT] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .unwrap();
        let (proxy, host) = rt.block_on(async {
            (
                TcpListener::bind("127.0.0.1:0").await.unwrap(),
                TcpListener::bind("127.0.0.1:0").await.unwrap(),
            )
        });
        let target = host.local_addr().unwrap();
        let address = proxy.local_addr().unwrap().to_string();
        let endpoint = || syntra_tcp_endpoint_t {
            kind,
            address: view(address.as_bytes()),
            target_host: view(b"fixture.invalid"),
            target_port: target.port(),
        };
        let (key, pin) = generate_server_key().unwrap();
        let tunnel = rt.spawn(async move {
            let (mut stream, _) = proxy.accept().await.unwrap();
            proxy_hop(&mut stream, kind, target.port(), false).await;
            let mut upstream = TcpStream::connect(target).await.unwrap();
            tokio::io::copy_bidirectional(&mut stream, &mut upstream)
                .await
                .unwrap();
        });
        let (rc, id) = open(
            &bootstrap("", &pin),
            &[route(endpoint(), true)],
            &[endpoint()],
        );
        assert_eq!(rc, OK);
        let host = rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                let (stream, _) = host.accept().await.unwrap();
                syntra_net::tcp::accept_stream(
                    stream,
                    &syntra_core::secure_channel::ServerConfig {
                        mode: Mode::Bootstrap,
                        carrier: Carrier::Tcp,
                        server_key_id: 1,
                        scope: b"sdk".to_vec(),
                        private_key: key,
                        store: None,
                    },
                    Arc::new(
                        |_: &VerifiedIdentity| -> Result<Arc<dyn Authenticator>, AuthError> {
                            Ok(Arc::new(StaticToken::new(vec![3; 32], "fixture")))
                        },
                    ),
                    echo_fixture(),
                    Default::default(),
                    Default::default(),
                )
                .await
                .unwrap()
            })
            .await
            .unwrap()
        });
        assert_eq!(ready(id, &Ctx::new()).0, OK);
        assert_eq!(
            call(id, METHOD, b"hello\x00\xff", &Ctx::new()),
            (OK, 0, b"hello\x00\xff".to_vec())
        );
        assert_eq!(close(id, &Ctx::new()), OK);
        rt.block_on(async {
            host.close().await;
            tokio::time::timeout(Duration::from_secs(5), tunnel)
                .await
                .unwrap()
                .unwrap();
        });
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_auth_denial_blocks_the_lane_without_trying_allowlisted_direct_route() {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = proxy.local_addr().unwrap().to_string();
    let alternate = other.local_addr().unwrap().to_string();
    let endpoint = || syntra_tcp_endpoint_t {
        kind: HTTP_CONNECT,
        address: view(address.as_bytes()),
        target_host: view(b"fixture.invalid"),
        target_port: 443,
    };
    let (rc, id) = open(
        &config("", &[1; 32]),
        &[route(endpoint(), true), route(direct(&alternate), false)],
        &[endpoint(), direct(&alternate)],
    );
    assert_eq!(rc, OK);
    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut stream, _) = proxy.accept().await.unwrap();
        proxy_hop(&mut stream, HTTP_CONNECT, 443, true).await;
        assert_eq!(
            stream.read_u8().await.unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    })
    .await
    .unwrap();
    assert_eq!(ready(id, &Ctx::new()).0, NOT_READY);
    assert_eq!(
        lookup(id).unwrap().status(Lane::Interactive).unwrap(),
        LifecycleStatus::Blocked(syntra_net::client::Failure::Authentication)
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), other.accept())
            .await
            .is_err()
    );
    assert_eq!(close(id, &Ctx::new()), OK);
}
