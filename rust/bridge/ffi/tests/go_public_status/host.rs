use super::*;
use syntra_core::{ErrorCode, SyntraError, MAX_DIAGNOSTIC_BYTES};

#[tokio::test]
#[ignore = "requires linked Go fixture SYNTRA_GO_INTEROP"]
async fn rust_client_observes_go_provider_public_status() {
    use ErrorCode::*;
    const PERMIT: &str = "/interop.Service/Permit";
    const BAD_CODE: &str = "/interop.Service/PermitBadCode";
    const DIRECT: &str = "/interop.Service/Direct";
    const WRAPPER: &str = "/interop.Service/Wrapper";
    let (key, pin) = generate_server_key().unwrap();
    let mut peer = GoPeer::start(&["public-status"], key.expose());
    let mut line = String::new();
    BufReader::new(peer.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let port = line.trim().parse::<u16>().unwrap();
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
    let generic = "application request failed";
    let limit = "é".repeat(MAX_DIAGNOSTIC_BYTES / 2);
    for (method, payload, want_code, want_message) in [
        (METHOD, "public", NotFound, "Not available here."),
        (METHOD, "wrapped", NotFound, generic),
        (METHOD, "private", Internal, generic),
        (METHOD, "panic", Internal, generic),
        (METHOD, "limit", NotFound, limit.as_str()),
        (METHOD, "too-long", NotFound, generic),
        (METHOD, "bad-utf8", NotFound, generic),
        (METHOD, "control", NotFound, generic),
        (METHOD, "empty", NotFound, generic),
        (PERMIT, "", PermissionDenied, "Access denied."),
        (BAD_CODE, "", PermissionDenied, generic),
        (DIRECT, "", FailedPrecondition, "No active revision."),
        (WRAPPER, "classify", InvalidArgument, "Invalid request."),
        (WRAPPER, "scoped", Unavailable, "Temporarily unavailable."),
        (WRAPPER, "ordinary", NotFound, "Not available here."),
    ] {
        match client
            .conn
            .call(method, payload.as_bytes().to_vec(), 2500)
            .await
        {
            Err(SyntraError::Rpc {
                code,
                raw_code: None,
                message,
            }) => {
                assert_eq!(
                    (code, message.as_str()),
                    (want_code, want_message),
                    "{method}: {payload}"
                );
            }
            other => panic!("{method}: {payload}: expected a wire failure, got {other:?}"),
        }
    }
    let result = client.conn.call(METHOD, b"ok".to_vec(), 2500).await;
    assert_eq!(result.unwrap(), b"ok");
    client.close().await;
    peer.finish();
}
