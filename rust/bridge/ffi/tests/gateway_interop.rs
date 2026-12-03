//! Mixed Go gateway, Go peer and native Rust peer over protected loopback TCP.
#![cfg(all(feature = "go-tcp", target_os = "linux", target_env = "gnu"))]

use std::{
    io::{Read, Write},
    net::Ipv4Addr,
    process::{Child, Command, Stdio},
    time::Duration,
};
use syntra_core::secure_channel::{Carrier, ClientConfig, Context, Mode, Secret32};
use syntra_net::tcp;

struct Fixture(Child);
impl Drop for Fixture {
    fn drop(&mut self) {
        // wait closes stdin on panic as well; the outer timeout bounds reaping.
        let _ = self.0.wait();
    }
}

#[tokio::test]
#[ignore = "requires SYNTRA_TWOPEER built from rust/bridge/go/tests/twopeer"]
async fn mixed_go_gateway_rust_peer() {
    const WHO: &str = "/example.Gateway/WhoAmI";
    let exe = std::env::var_os("SYNTRA_TWOPEER").expect("supply the linked twopeer program");
    let mut peer = Fixture(
        Command::new("timeout")
            .args(["--kill-after=1s", "35s"])
            .arg(exe)
            .arg("mixed-pipe")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // Pin and bootstrap inputs come only from the trusted child's inherited pipe.
    let mut provision = [0; 2 + 32 + 32 + 96];
    peer.0
        .stdout
        .take()
        .unwrap()
        .read_exact(&mut provision)
        .unwrap();
    let port = u16::from_be_bytes(provision[..2].try_into().unwrap());
    let pin = provision[2..34].try_into().unwrap();
    let base = Context {
        mode: Mode::Bootstrap,
        carrier: Carrier::Tcp,
        server_key_id: 1,
        scope: b"twopeer".to_vec(),
        epoch: 0,
        handle: [0; 8],
    };
    let connect = |context, authorization_key, credential| {
        tcp::connect(
            (Ipv4Addr::LOCALHOST, port),
            ClientConfig {
                context,
                server_public_key: pin,
                authorization_key,
            },
            credential,
            Default::default(),
            Default::default(),
        )
    };
    let bootstrap = connect(base.clone(), None, provision[34..66].to_vec())
        .await
        .unwrap();
    let grant = bootstrap
        .conn
        .call("/example.Gateway/Enroll", provision[66..].to_vec(), 5000)
        .await
        .unwrap();
    bootstrap.close().await;
    assert_eq!(grant.len(), 80, "bad enrollment reply length");
    let handle = grant[8..16].try_into().unwrap();
    let returning = Context {
        mode: Mode::Returning,
        epoch: u64::from_be_bytes(grant[..8].try_into().unwrap()),
        handle,
        ..base
    };
    let reconnect = || {
        connect(
            returning.clone(),
            Some(Secret32::new(grant[16..48].try_into().unwrap())),
            grant[48..].to_vec(),
        )
    };
    let first = reconnect().await.unwrap();
    assert_eq!(first.conn.call(WHO, vec![], 5000).await.unwrap(), handle);
    first.close().await;
    let rust = reconnect().await.unwrap();
    assert_eq!(rust.conn.call(WHO, vec![], 5000).await.unwrap(), handle);
    let control = peer.0.stdin.as_mut().unwrap();
    control.write_all(&handle).unwrap();
    // Go gets 0 and 2, then is revoked; only Rust should receive 1 and 3.
    for seq in [1, 3] {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), rust.conn.next_notification())
                .await
                .unwrap(),
            Some(vec![seq])
        );
    }
    assert_eq!(rust.conn.call(WHO, vec![], 5000).await.unwrap(), handle);
    rust.close().await;
    control.write_all(&[1]).unwrap();
    let status = peer.0.wait().unwrap();
    assert!(status.success(), "Go fixture: {status}");
}
