//! Go target for the blocking SDK ABI. The projections below describe what C
//! cannot: Go receiver names, field grouping, and the meaning of counted bytes.
#[path = "go_header.rs"]
mod header;
#[path = "go_recovery.rs"]
mod recovery;
#[path = "go_recovery_host.rs"]
mod recovery_host;
use header::{invalid, Field, Header};
use std::{
    fs,
    io::{self, Write},
    path::Path,
};

fn exported(name: &str) -> String {
    name.split('_')
        .map(|s| match s {
            "id" => "ID".into(),
            _ => {
                let mut letters = s.chars();
                letters
                    .next()
                    .map(|c| c.to_ascii_uppercase().to_string())
                    .unwrap_or_default()
                    + letters.as_str()
            }
        })
        .collect()
}

const CLIENT: &str = "syntra_managed_config_t";
const SERVER: &str = "syntra_listener_config_t";
const ENROLLMENT: &str = "scope server_key_id handle epoch authorization_key credential";

fn config_field(name: &str) -> io::Result<(&'static str, &'static str)> {
    Ok(match name {
        "address" | "scope" | "methods" => ("syntra_view_t", "string"),
        "server_pin" | "private_key" | "authorization_key" => ("syntra_view_t", "[32]byte"),
        "handle" => ("syntra_view_t", "[8]byte"),
        "credential" => ("syntra_view_t", "[]byte"),
        "mode" | "server_key_id" => ("uint32_t", "uint32"),
        "epoch" => ("uint64_t", "uint64"),
        _ => return Err(invalid(format!("unknown config field: {name}"))),
    })
}

fn types(h: &Header, s: &mut String) -> io::Result<()> {
    for (owner, native, public, layout) in [
        ("Client", CLIENT, "address server_pin", "address scope server_pin credential mode server_key_id epoch handle authorization_key"),
        ("Server", SERVER, "address private_key", "address scope private_key credential handle authorization_key server_key_id epoch methods"),
    ] {
        let fields = h.record(native)?;
        // Go initializers use field names, but the linked Rust archive reads by offset.
        if fields.iter().map(|f| f.name.as_str()).ne(layout.split_whitespace()) {
            return Err(invalid(format!("unexpected layout of {native}; expected {layout}")));
        }
        for f in fields {
            if f.ty != config_field(&f.name)?.0 {
                return Err(invalid(format!("unsupported {native} field: {f:?}")));
            }
        }
        if native == CLIENT {
            s.push_str("// Enrollment is one out-of-band provisioned returning identity.\ntype Enrollment struct {\n");
            for name in ENROLLMENT.split_whitespace() {
                s.push_str(&format!("\t{} {}\n", exported(name), config_field(name)?.1));
            }
            s.push_str("}\n\n");
        }
        s.push_str(&format!("// {owner}Config is copied during construction. Never log individual fields.\ntype {owner}Config struct {{\n\tEnrollment\n"));
        for name in public.split_whitespace() {
            s.push_str(&format!("\t{} {}\n", exported(name), config_field(name)?.1));
        }
        if native == SERVER {
            s.push_str("\tHandlers map[string]Handler\n");
        }
        s.push_str("}\n\n");

        s.push_str(&format!("func (cfg *{owner}Config) marshal(p *buffers"));
        if native == SERVER {
            s.push_str(", methods string");
        }
        s.push_str(&format!(") C.{native} {{\n\treturn C.{native}{{\n"));
        for f in fields {
            let go = format!("cfg.{}", exported(&f.name));
            let value = match f.name.as_str() {
                "mode" => "C.SYNTRA_MANAGED_RETURNING".into(),
                "methods" => "p.view([]byte(methods))".into(),
                _ => match config_field(&f.name)?.1 {
                    "string" => format!("p.view([]byte({go}))"),
                    "[]byte" => format!("p.view({go})"),
                    "[32]byte" | "[8]byte" => format!("p.view({go}[:])"),
                    _ => format!("C.{}({go})", f.ty),
                },
            };
            s.push_str(&format!("\t\t{}: {value},\n", f.name));
        }
        s.push_str("\t}\n}\n\n");
        s.push_str(&format!("// {owner} copies refer to the same Rust owner. Call Shutdown explicitly.\ntype {owner} struct {{\n\tid C.uint64_t\n"));
        if native == SERVER {
            s.push_str("\taddr netip.AddrPort\n");
        }
        s.push_str("}\n\n");
    }
    for name in [
        "Enrollment",
        "ClientConfig",
        "ServerConfig",
        "GatewayConfig",
        "BootstrapConfig",
    ] {
        s.push_str(&format!("func ({name}) Format(w fmt.State, _ rune) {{ fmt.Fprint(w, \"syntra.{name}{{redacted}}\") }}\n"));
    }
    for (record, expected) in [
        ("syntra_view_t", "const uint8_t * data;uintptr_t len"),
        ("syntra_bytes_t", "uint8_t * data;uintptr_t len"),
        ("syntra_tcp_endpoint_t", "uint32_t kind;syntra_view_t address;syntra_view_t target_host;uint16_t target_port"),
        ("syntra_tcp_route_t", "syntra_tcp_endpoint_t endpoint;syntra_view_t proxy_username;syntra_view_t proxy_password"),
        ("syntra_tcp_route_policy_t", "const syntra_tcp_route_t * routes;uintptr_t route_count;const syntra_tcp_endpoint_t * allowlist;uintptr_t allowlist_count"),
        ("syntra_gateway_config_t", "syntra_view_t address;syntra_view_t scope;syntra_view_t private_key;syntra_view_t bootstrap_credential;syntra_view_t bootstrap_methods;syntra_view_t returning_methods;uint32_t server_key_id"),
        ("syntra_tcp_attempt_limits_t", "uint32_t global_per_second;uint32_t global_burst;uint32_t per_ip_per_second;uint32_t per_ip_burst;uint32_t max_tracked_ips"),
        ("syntra_tcp_fractional_attempt_limits_t", "uint64_t global_micros_per_second;uint64_t per_ip_micros_per_second;uint32_t global_burst;uint32_t per_ip_burst;uint32_t max_tracked_ips"),
        ("syntra_provider_gateway_config_t", "syntra_view_t address;syntra_view_t scope;syntra_view_t private_key;syntra_view_t bootstrap_methods;syntra_view_t returning_methods;uint32_t server_key_id;uint32_t allow_empty_bootstrap;uint32_t allow_empty_returning;syntra_view_t terminal_methods;uint32_t terminal_read_ms;uint32_t max_connections;uint32_t allow_wildcard_bind;uint32_t max_connections_per_ip;uint32_t max_request_budget_ms;syntra_tcp_attempt_limits_t attempt_limits"),
        ("syntra_provider_gateway_budget_config_t", "uint32_t max_connections;uint32_t max_executions;syntra_tcp_attempt_limits_t attempt_limits;uint32_t attempt_idle_ttl_ms"),
        ("syntra_provider_gateway_options_t", "uint64_t budget;uint32_t max_rpcs_per_socket;syntra_view_t media_directory;syntra_view_t media_grants"),
        ("syntra_provider_peer_t", "uint8_t ip[16];uint8_t handshake_hash[32];uint32_t verified"),
        ("syntra_provider_info_t", "syntra_bytes_t scope;syntra_bytes_t principal;uint64_t connection;uint64_t handle;uint64_t epoch;uint32_t server_key_id;syntra_provider_peer_t peer"),
        ("syntra_managed_result_t", "int32_t grpc_code;uint32_t has_data;uint64_t generation;uint64_t dropped_count;uint64_t dropped_bytes;syntra_bytes_t data"),
        ("syntra_manifest_t", "uint8_t object[16];uint8_t transfer_id[16];uint8_t sha256[32];uint64_t version;uint64_t length"),
        ("syntra_progress_t", "uint64_t completed_rpcs;uint64_t request_bytes;uint64_t response_bytes;uint64_t object_bytes"),
        (
            "syntra_lane_status_t",
            "uint32_t state;uint32_t attempt;uint64_t generation",
        ),
    ] {
        let fields = h.record(record)?;
        if fields
            .iter()
            .map(|f| format!("{} {}", f.ty, f.name))
            .ne(expected.split(';'))
        {
            return Err(invalid(format!("unexpected layout of {record}")));
        }
        if record == "syntra_lane_status_t" {
            s.push_str("\n// Status is a lane snapshot, not a readiness guarantee.\ntype Status struct {\n");
            let mut values = Vec::new();
            for f in fields {
                let ty = if f.name == "state" {
                    "State"
                } else {
                    f.ty.trim_end_matches("_t")
                };
                s.push_str(&format!("\t{} {ty}\n", exported(&f.name)));
                values.push(format!("{}: {ty}(s.{})", exported(&f.name), f.name));
            }
            s.push_str(&format!(
                "}}\n\nfunc snapshot(s C.{record}) Status {{\n\treturn Status{{{}}}\n}}\n",
                values.join(", ")
            ));
        }
    }
    Ok(())
}

fn constants(root: &Path, h: &Header, s: &mut String) -> io::Result<()> {
    for (name, value) in [
        ("SYNTRA_OK", 0),
        ("SYNTRA_MANAGED_RETURNING", 2),
        ("SYNTRA_GO_TCP_DIRECT", 1),
        ("SYNTRA_GO_TCP_SOCKS5", 2),
        ("SYNTRA_GO_TCP_HTTP_CONNECT", 3),
        ("SYNTRA_SDK_CANCELLED", -20),
        ("SYNTRA_SDK_DEADLINE", -21),
        ("SYNTRA_SDK_NOT_READY", -22),
        ("SYNTRA_SDK_NOTIFICATION_PAYLOAD", 1),
        ("SYNTRA_SDK_NOTIFICATION_LOSS", 2),
        ("SYNTRA_SDK_NOTIFICATION_CLOSED", 3),
        ("SYNTRA_MANAGED_INTERACTIVE", 1),
        ("SYNTRA_MANAGED_BULK", 2),
        ("SYNTRA_MANAGED_PAUSE", 1),
        ("SYNTRA_MANAGED_RESUME", 2),
        ("SYNTRA_MANAGED_NETWORK_DOWN", 3),
        ("SYNTRA_MANAGED_NETWORK_UP", 4),
        ("SYNTRA_MANAGED_WAKE", 5),
        ("SYNTRA_MANAGED_RETRY", 6),
    ] {
        if h.number(name)? != value {
            return Err(invalid(format!("incompatible {name}")));
        }
    }
    s.push_str("\n// State identifies a lane lifecycle state.\ntype State uint32\n\nconst (\n");
    for name in "starting connecting ready backoff paused offline blocked exhausted stopping stopped shutdown_incomplete retired".split_whitespace() {
        let macro_name = format!("SYNTRA_MANAGED_{}", name.to_ascii_uppercase());
        h.number(&macro_name)?;
        s.push_str(&format!("\t{} State = C.{macro_name}\n", exported(name)));
    }
    s.push_str(")\n\n// NativeError is a local SDK or admission failure.\ntype NativeError int32\n\nconst (\n");
    let errors = [
        ("PENDING", "Pending", "pending"),
        ("SHUTDOWN_INCOMPLETE", "Incomplete", "shutdown incomplete"),
        ("INVALID", "Invalid", "invalid argument"),
        ("CLOSED", "Closed", "closed"),
        ("ABI_MISMATCH", "Mismatch", "ABI mismatch"),
        ("INTERNAL", "Internal", "internal ABI failure"),
        ("STALE", "Stale", "stale operation"),
        ("BUSY", "Busy", "busy"),
    ];
    for (c, name, _) in errors {
        h.number(&format!("SYNTRA_{c}"))?;
        s.push_str(&format!("\tErr{name} NativeError = C.SYNTRA_{c}\n"));
    }
    s.push_str(")\n\nfunc (e NativeError) Error() string {\n\tswitch e {\n");
    for (_, name, label) in errors {
        s.push_str(&format!("\tcase Err{name}: return \"syntra: {label}\"\n"));
    }
    s.push_str("\t}\n\treturn fmt.Sprintf(\"syntra: ABI status %d\", int32(e))\n}\n");

    // Core, not a second Go registry, assigns RPC codes. Read only this enum;
    // no generated protobuf or protobuf runtime is part of the Go module.
    let proto = fs::read_to_string(root.join("proto/syntra/v1/errors.proto"))?;
    let text = proto
        .lines()
        .map(|l| l.split("//").next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    let entries = text
        .split_once("enum ErrorCode {")
        .and_then(|(_, t)| t.split_once('}'))
        .ok_or_else(|| invalid("missing ErrorCode registry"))?
        .0;
    s.push_str("\n// RPCError retains the numeric code of an admitted RPC.\ntype RPCError int32\n\nconst (\n");
    let mut count = 0;
    for row in entries.trim().split_terminator(';') {
        let (name, value) = row
            .trim()
            .split_once('=')
            .ok_or_else(|| invalid("unsupported ErrorCode entry"))?;
        let name = name
            .trim()
            .strip_prefix("ERROR_CODE_")
            .ok_or_else(|| invalid("unsupported ErrorCode name"))?;
        if !name.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
            || value.trim().parse::<i32>().ok() != Some(count)
            || (count == 0) != (name == "UNSPECIFIED")
        {
            return Err(invalid("unsupported ErrorCode registry"));
        }
        if count > 0 {
            s.push_str(&format!(
                "\tRPC{} RPCError = {count}\n",
                exported(&name.to_ascii_lowercase())
            ));
        }
        count += 1;
    }
    if count != 17 {
        return Err(invalid("unsupported Core error range"));
    }
    s.push_str(")\n");
    Ok(())
}

// Order, names AND types matter: swapping two views or two uint64_t arguments
// compiles in cgo but can bind a payload or completion to the wrong operation.
const METHODS: &[(&str, &str, &str, &str)] = &[
    ("open", "Client", "Open", "config id"),
    ("open_ws", "Client", "OpenWS", "config id"),
    ("open_wss", "Client", "OpenWSS", "config server_name roots root_count id"),
    (
        "listen",
        "Server",
        "Listen",
        "config handlers start finish_cookie drop_owner id port",
    ),
    (
        "listen_ws",
        "Server",
        "ListenWS",
        "config handlers start finish_cookie drop_owner id port",
    ),
    (
        "listen_wss",
        "Server",
        "ListenWSS",
        "config server_name chain chain_count tls_private_key handlers start finish_cookie drop_owner id port",
    ),
    ("status", "Client", "Status", "id status"),
    ("ready", "Client", "WaitReady", "id ctx probe status"),
    (
        "call",
        "Client",
        "Call",
        "id method payload timeout_ms ctx probe rpc_code result",
    ),
    (
        "call_bulk",
        "Client",
        "CallBulk",
        "id method payload timeout_ms ctx probe rpc_code result",
    ),
    ("complete", "Server", "complete", "id token rpc_code result"),
    ("complete_status", "Server", "completeStatus", "id token rpc_code public_text"),
    ("client_close", "Client", "Shutdown", "id ctx probe"),
    ("server_close", "Server", "Shutdown", "id ctx probe"),
    ("server_wait", "Server", "Wait", "id ctx probe"),
];

fn method(s: &mut String, native: &str, owner: &str, name: &str, args: &[Field]) -> io::Result<()> {
    let has = |n: &str| args.iter().any(|f| f.name == n);
    let ctor = has("config");
    let completion = has("token");
    let listener = has("handlers");
    let wss = has("server_name");
    let call = has("payload");
    let mut params = Vec::new();
    if has("ctx") {
        params.push("ctx context.Context".into());
    }
    if ctor {
        params.push(format!("cfg {owner}Config"));
        if wss {
            params.push(format!("tls WSS{owner}TLS"));
        }
    }
    let mut actuals = Vec::new();
    let mut locals = String::new();
    for f in args {
        let (ty, expr) = match f.name.as_str() {
            "config" if listener => ("const syntra_listener_config_t *", "&config"),
            "config" => ("const syntra_managed_config_t *", "&config"),
            "server_name" => ("syntra_view_t", "p.view([]byte(tls.ServerName))"),
            "roots" | "chain" => ("const syntra_view_t *", "&certs[0]"),
            "root_count" | "chain_count" => ("uintptr_t", "C.uintptr_t(len(certs))"),
            "tls_private_key" => ("syntra_view_t", "p.view(tls.PrivateKeyDER)"),
            "ctx" => ("uintptr_t", "C.uintptr_t(probe)"),
            "handlers" => ("uintptr_t", "C.uintptr_t(handlers)"),
            "probe" | "start" | "finish_cookie" | "drop_owner" => {
                let cb = CALLBACKS
                    .iter()
                    .find(|(n, _, _, _, _)| *n == f.name)
                    .ok_or_else(|| invalid("unknown callback"))?;
                if f.ty != cb.1 {
                    return Err(invalid(format!("unexpected {native} callback: {f:?}")));
                }
                actuals.push(format!("C.{}(C.syntraGo{})", f.ty, exported(&f.name)));
                continue;
            }
            "id" if ctor => ("uint64_t *", "&id"),
            "id" => ("uint64_t", "o.id"),
            "port" => ("uint16_t *", "&port"),
            "status" => ("syntra_lane_status_t *", "&status"),
            "method" => {
                params.push("method string".into());
                ("syntra_view_t", "methodView")
            }
            "payload" => {
                params.push("payload []byte".into());
                ("syntra_view_t", "payloadView")
            }
            "timeout_ms" => ("uint32_t", "ms"),
            "rpc_code" if call => ("int32_t *", "&rpc_code"),
            "result" if call => ("syntra_bytes_t *", "&result"),
            "token" => {
                params.push("token C.uint64_t".into());
                ("uint64_t", "token")
            }
            "rpc_code" => {
                params.push("code RPCError".into());
                ("int32_t", "C.int32_t(code)")
            }
            "result" => {
                params.push("data []byte".into());
                ("syntra_view_t", "p.view(data)")
            }
            "public_text" => {
                params.push("text string".into());
                ("syntra_view_t", "p.view([]byte(text))")
            }
            _ => return Err(invalid(format!("unsupported {native} parameter: {f:?}"))),
        };
        if ty != f.ty {
            return Err(invalid(format!(
                "unexpected {native} parameter: {f:?} (expected {ty})"
            )));
        }
        if let Some(base) = ty.strip_suffix(" *").filter(|_| !ty.starts_with("const ")) {
            locals.push_str(&format!("\tvar {} C.{base}\n", f.name));
        }
        actuals.push(expr.into());
    }
    let receiver = if ctor {
        String::new()
    } else {
        format!("(o {owner}) ")
    };
    let (result, failure, doc) = match name {
        "Open" => (
            format!(" (*{owner}, error)"),
            "nil, ",
            "starts a client without waiting for peer authentication.",
        ),
        "OpenWSS" => (
            format!(" (*{owner}, error)"),
            "nil, ",
            "starts a Returning interactive client on one explicitly trusted WSS endpoint.\n// Call WaitReady to observe peer authentication. Bulk and recovery are not available.",
        ),
        "OpenWS" => (
            format!(" (*{owner}, error)"),
            "nil, ",
            "starts a development-only Returning client on a numeric loopback WS endpoint.\n// The Noise pin is required. Call WaitReady to observe peer authentication.\n// No TLS, bulk, recovery, or carrier fallback.",
        ),
        "Listen" => (
            format!(" (*{owner}, error)"),
            "nil, ",
            "binds the endpoint and snapshots its exact method registrations.",
        ),
        "ListenWSS" => (
            format!(" (*{owner}, error)"),
            "nil, ",
            "binds one TLS 1.3 endpoint with a single Returning enrollment and exact methods.",
        ),
        "ListenWS" => (
            format!(" (*{owner}, error)"),
            "nil, ",
            "binds a development-only plain WS listener on a numeric loopback address\n// with a single Returning enrollment and exact method registrations.",
        ),
        "Status" => (
            " (Status, error)".into(),
            "Status{}, ",
            "reports the current interactive lane.",
        ),
        "Call" => (
            " ([]byte, error)".into(),
            "nil, ",
            "submits one RPC. Cancellation does not undo its effects or replay it.",
        ),
        "CallBulk" => (
            " ([]byte, error)".into(),
            "nil, ",
            "submits one Returning RPC on the on-demand media lane. ErrPending\n// means nothing was submitted. Cancellation does not undo its effects or replay it.",
        ),
        "complete" | "completeStatus" => (String::new(), "", ""),
        "WaitReady" => (
            " error".into(),
            "",
            "waits for authentication, terminal failure, or context cancellation.",
        ),
        "Wait" => (
            " error".into(),
            "",
            "observes listener exit without initiating shutdown or joining callbacks.\n// It returns nil on normal stop, ErrInternal on listener failure, or ctx.Err()\n// if the wait is canceled. A new wait after joined Shutdown returns ErrClosed.",
        ),
        "Shutdown" => (
            " error".into(),
            "",
            "starts shutdown even when ctx has expired. Call it again to join.",
        ),
        _ => return Err(invalid(format!("unknown Go operation: {name}"))),
    };
    s.push('\n');
    if !doc.is_empty() {
        s.push_str(&format!("// {name} {doc}\n"));
    }
    s.push_str(&format!(
        "func {receiver}{name}({}){result} {{\n",
        params.join(", ")
    ));
    if !ctor && !completion {
        let zero_err = if name == "Shutdown" {
            "nil"
        } else {
            "ErrClosed"
        };
        s.push_str(&format!(
            "\tif o.id == 0 {{ return {failure}{zero_err} }}\n"
        ));
    }
    if ctor || call || completion {
        s.push_str("\tvar p buffers\n\tdefer p.release()\n");
    }
    if ctor {
        let addr = if listener { "addr" } else { "_" };
        s.push_str(&format!("\t{addr}, err := endpoint(cfg.Scope, cfg.Credential, cfg.Address, {listener})\n\tif err != nil {{ return nil, err }}\n"));
        if wss {
            let certificates = if listener {
                "tls.CertificateChainDER"
            } else {
                "tls.RootsDER"
            };
            if listener {
                s.push_str("\tif len(tls.PrivateKeyDER) == 0 || len(tls.PrivateKeyDER) > maxTLSDER { return nil, ErrInvalid }\n");
            }
            s.push_str(&format!("\tcerts, err := p.wssCertificates(tls.ServerName, {certificates})\n\tif err != nil {{ return nil, err }}\n"));
        }
        if listener {
            s.push_str("\ttable, methods, err := registrations(cfg.Handlers)\n\tif err != nil { return nil, err }\n\tconfig := cfg.marshal(&p, methods)\n\thandlers := cgo.NewHandle(dispatchTables{ordinary: table})\n");
        } else {
            s.push_str("\tconfig := cfg.marshal(&p)\n");
        }
    }
    if call {
        s.push_str("\tif len(method) > maxMethod || len(payload) > maxFrame { return nil, ErrInvalid }\n\tmethodView, payloadView := p.view([]byte(method)), p.view(payload)\n");
    }
    if has("ctx") {
        s.push_str("\tprobe := cgo.NewHandle(probeContext{ctx})\n\tdefer probe.Delete()\n");
    }
    s.push_str(&locals);
    if has("timeout_ms") {
        // Sample after all Go marshalling and handle setup; Rust receives the remaining budget.
        s.push_str("\tms, err := timeout(ctx)\n\tif err != nil { return nil, err }\n");
    }
    let rc = if completion { "" } else { "rc := " };
    s.push_str(&format!("\t{rc}C.{native}({})\n", actuals.join(", ")));
    if name == "WaitReady" {
        s.push_str(
            "\tif rc == C.SYNTRA_SDK_NOT_READY { return ReadinessError{State(status.state)} }\n",
        );
    }
    if ctor || call || name == "Status" {
        s.push_str("\tif err := sdkError(rc); err != nil {\n");
        if listener {
            s.push_str("\t\thandlers.Delete() // Rust only takes ownership on success.\n");
        }
        s.push_str(&format!("\t\treturn {failure}err\n\t}}\n"));
        if ctor {
            let addr = if listener {
                ", addr: netip.AddrPortFrom(addr.Addr(), uint16(port))"
            } else {
                ""
            };
            s.push_str(&format!("\treturn &{owner}{{id: id{addr}}}, nil\n"));
        } else if call {
            s.push_str("\tdefer C.syntra_free(result.data, result.len)\n\tif rpc_code != 0 { return nil, RPCError(rpc_code) }\n\tif result.len > maxFrame || (result.len != 0 && result.data == nil) { return nil, ErrInternal }\n\treturn C.GoBytes(unsafe.Pointer(result.data), C.int(result.len)), nil\n");
        } else {
            s.push_str("\treturn snapshot(status), nil\n");
        }
    } else if !completion {
        s.push_str("\treturn sdkError(rc)\n");
    }
    s.push_str("}\n");
    Ok(())
}

const CALLBACKS: &[(&str, &str, &str, &str, &str)] = &[
    ("probe", "syntra_sdk_probe_fn", "int32_t", "uintptr_t", "h"),
    (
        "start",
        "syntra_sdk_start_fn",
        "uintptr_t",
        "uintptr_t uint64_t uint64_t syntra_view_t syntra_view_t",
        "h id token method payload",
    ),
    (
        "finish_cookie",
        "syntra_sdk_drop_fn",
        "void",
        "uintptr_t",
        "h",
    ),
    ("drop_owner", "syntra_sdk_drop_fn", "void", "uintptr_t", "h"),
];

const GATEWAY_CALLS: &[(&str, &str)] = &[
    ("gateway", "const syntra_gateway_config_t * config;uintptr_t handlers;syntra_sdk_start_fn start;syntra_sdk_drop_fn finish_cookie;syntra_sdk_drop_fn drop_owner;uint64_t * id;uint16_t * port"),
    ("open_bootstrap", "const syntra_managed_config_t * config;uint64_t * id"),
    ("add_peer", "uint64_t id;syntra_view_t scope;uint32_t server_key_id;syntra_view_t handle;uint64_t epoch;syntra_view_t authorization_key;syntra_view_t credential"),
    ("revoke_peer", "uint64_t id;syntra_view_t handle"),
    ("notify_peer", "uint64_t id;syntra_view_t handle;syntra_view_t payload"),
    ("dispatch_peer", "uint64_t id;uint64_t token;uint64_t * peer"),
    ("provider_gateway", "const syntra_provider_gateway_config_t * config;uintptr_t handlers;syntra_sdk_start_fn start;syntra_sdk_drop_fn finish_cookie;syntra_sdk_drop_fn drop_owner;uint64_t * id;uint16_t * port"),
    ("provider_gateway_media", "const syntra_provider_gateway_config_t * config;syntra_view_t directory;syntra_view_t grants;uintptr_t handlers;syntra_sdk_start_fn start;syntra_sdk_drop_fn finish_cookie;syntra_sdk_drop_fn drop_owner;uint64_t * id;uint16_t * port"),
    ("provider_check_scoped_budget", "uint64_t id;uint64_t token;syntra_view_t operation"),
    ("provider_budget_open", "const syntra_provider_gateway_budget_config_t * config;uint64_t * id"),
    ("provider_budget_open_fractional", "const syntra_provider_gateway_budget_config_t * config;const syntra_tcp_fractional_attempt_limits_t * attempts;uint64_t * id"),
    ("provider_budget_close", "uint64_t id"),
    ("provider_gateway_with_options", "const syntra_provider_gateway_config_t * config;const syntra_provider_gateway_options_t * options;uintptr_t handlers;syntra_sdk_start_fn start;syntra_sdk_drop_fn finish_cookie;syntra_sdk_drop_fn drop_owner;syntra_sdk_host_recovery_work_fn work;uint64_t * id;uint16_t * port"),
    ("provider_info", "uint64_t id;uint64_t token;syntra_provider_info_t * info"),
    ("provider_complete", "uint64_t id;uint64_t token;int32_t code;syntra_view_t result"),
    ("provider_budget", "uint64_t id;uint64_t token;uint64_t * remaining_ns"),
    ("provider_retire", "uint64_t id;uint64_t token;uint64_t revision"),
    ("provider_retire_scoped", "uint64_t id;uint64_t token;uint64_t revision;syntra_view_t operation"),
    ("provider_notify", "uint64_t id;uint64_t connection;syntra_view_t payload"),
    ("provider_socket_closed", "uint64_t id;uint64_t connection"),
    ("provider_set_scope", "uint64_t id;uint64_t token;syntra_view_t group;uint64_t epoch"),
    ("provider_close_group_before", "uint64_t id;syntra_view_t group;uint64_t epoch;uint32_t unclassified;uintptr_t ctx;syntra_sdk_probe_fn probe"),
    ("provider_close_generation", "uint64_t id;uint64_t handle;uint64_t epoch;uintptr_t ctx;syntra_sdk_probe_fn probe"),
    ("provider_close_generation_owned", "uint64_t id;uint64_t handle;uint64_t epoch;syntra_view_t owner;uintptr_t ctx;syntra_sdk_probe_fn probe;uint32_t * retained"),
    ("provider_close_group_before_report", "uint64_t id;syntra_view_t group;uint64_t epoch;uint32_t unclassified;uintptr_t ctx;syntra_sdk_probe_fn probe;uint64_t * joined"),
    ("provider_close_generation_report", "uint64_t id;uint64_t handle;uint64_t epoch;syntra_view_t owner;uintptr_t ctx;syntra_sdk_probe_fn probe;uint64_t * joined;uint32_t * retained"),
    ("provider_close_group_before_connections", "uint64_t id;syntra_view_t group;uint64_t epoch;uint32_t unclassified;uintptr_t ctx;syntra_sdk_probe_fn probe;syntra_bytes_t * joined"),
    ("provider_close_generation_connections", "uint64_t id;uint64_t handle;uint64_t epoch;syntra_view_t owner;uintptr_t ctx;syntra_sdk_probe_fn probe;syntra_bytes_t * joined;uint32_t * retained"),
    ("next_notification", "uint64_t id;uintptr_t ctx;syntra_sdk_probe_fn probe;syntra_managed_result_t * result"),
    ("observe_notification", "uint64_t id;uintptr_t ctx;syntra_sdk_probe_fn probe;syntra_managed_result_t * result;uint32_t * kind"),
];

const CLIENT_CONTROLS: &[(&str, &str)] = &[
    ("lane_status", "uint64_t id;uint32_t lane;syntra_lane_status_t * status"),
    ("client_control", "uint64_t id;uint32_t action"),
    ("upload", "uint64_t id;const syntra_manifest_t * manifest;syntra_view_t source_path;uint64_t * token"),
    ("download", "uint64_t id;const syntra_manifest_t * manifest;syntra_view_t database_path;syntra_view_t store_scope;syntra_view_t destination_path;uint64_t * token"),
    ("transfer_status", "uint64_t id;uint64_t token;syntra_progress_t * progress;int32_t * rpc_code"),
    ("transfer_cancel", "uint64_t id;uint64_t token"),
    ("transfer_release", "uint64_t id;uint64_t token"),
];

const TCP_ROUTES: &[(&str, &str)] = &[
    ("open_tcp_routes", "const syntra_managed_config_t * config;const syntra_tcp_route_policy_t * policy;uint64_t * id"),
    ("open_tcp_empty_hello", "const syntra_managed_config_t * config;const syntra_tcp_route_policy_t * policy;uint64_t * id"),
    ("open_tcp_routes_recovery", "const syntra_managed_config_t * config;const syntra_tcp_route_policy_t * policy;const syntra_sdk_recovery_config_t * recovery;uintptr_t cookie;syntra_sdk_recovery_work_fn work;syntra_sdk_drop_fn drop_owner;uint64_t * id"),
];

fn render(root: &Path, h: &Header) -> io::Result<String> {
    let mut s = String::from("// Code generated by Syntra bindgen. DO NOT EDIT.\n//go:build linux && cgo && (amd64 || arm64)\n\n// Package syntra serves and calls opaque RPCs over Rust-managed protected TCP or WSS.\npackage syntra\n\n/*\n");
    for arch in ["amd64", "arm64"] {
        s.push_str(&format!("#cgo {arch} LDFLAGS: ${{SRCDIR}}/internal/ffi/libsyntra_linux_{arch}.a -lgcc_s -lutil -lrt -lpthread -lm -ldl\n"));
    }
    s.push_str("#include \"internal/ffi/syntra_go.h\"\n");
    s.push_str(recovery::preamble(h)?);
    s.push_str(recovery_host::preamble(h)?);
    let mut exports = String::new();
    if h.callbacks.len() != 5 {
        return Err(invalid("unexpected SDK callback typedefs"));
    }
    for &(name, alias, ret, types, names) in CALLBACKS {
        let (r, args) = h
            .callbacks
            .get(alias)
            .ok_or_else(|| invalid(format!("missing callback {alias}")))?;
        if r != ret || args.iter().map(String::as_str).ne(types.split_whitespace()) {
            return Err(invalid(format!("incompatible callback {alias}")));
        }
        let symbol = format!("syntraGo{}", exported(name));
        s.push_str(&format!("extern {r} {symbol}({});\n", args.join(", ")));
        let params: Vec<_> = names
            .split_whitespace()
            .zip(args)
            .map(|(n, t)| format!("{n} C.{t}"))
            .collect();
        let result = if r == "void" {
            String::new()
        } else {
            format!(" C.{r}")
        };
        exports.push_str(&format!(
            "\n//export {symbol}\nfunc {symbol}({}){result} {{\n",
            params.join(", ")
        ));
        exports.push_str(match name {
            "probe" => "\treturn probeStatus(h)\n",
            "start" => START,
            "finish_cookie" => "\tif cancel, ok := handleValue[cancelCookie](h); ok { cancel.stop(); deleteHandle(h) }\n",
            "drop_owner" => "\tif _, ok := handleValue[dispatchTables](h); ok { deleteHandle(h); return }; if _, ok := handleValue[providerDispatch](h); ok { deleteHandle(h) }\n",
            _ => return Err(invalid(format!("unknown Go callback {name}"))),
        });
        exports.push_str("}\n");
    }
    s.push_str("*/\nimport \"C\"\n");
    s.push_str(GLUE);
    s.push_str(include_str!("wss.go.inc"));
    types(h, &mut s)?;
    constants(root, h, &mut s)?;
    if h.calls.len()
        != METHODS.len()
            + GATEWAY_CALLS.len()
            + CLIENT_CONTROLS.len()
            + TCP_ROUTES.len()
            + recovery::CALLS.len()
            + recovery_host::CALLS.len()
            + 1
        || !h.calls.contains_key("syntra_free")
    {
        return Err(invalid("unexpected SDK functions or missing syntra_free"));
    }
    for &(suffix, signature) in GATEWAY_CALLS
        .iter()
        .chain(CLIENT_CONTROLS)
        .chain(TCP_ROUTES)
        .chain(recovery::CALLS)
        .chain(recovery_host::CALLS)
    {
        let name = format!("syntra_sdk_{suffix}");
        let args = h
            .calls
            .get(&name)
            .ok_or_else(|| invalid(format!("missing {name}")))?;
        if args
            .iter()
            .map(|f| format!("{} {}", f.ty, f.name))
            .ne(signature.split(';'))
        {
            return Err(invalid(format!("incompatible parameters to {name}")));
        }
    }
    s.push_str(include_str!("gateway.go.inc"));
    s.push_str(include_str!("provider_gateway.go.inc"));
    s.push_str(include_str!("provider_media.go.inc"));
    s.push_str(include_str!("provider_terminal.go.inc"));
    s.push_str(include_str!("client_controls.go.inc"));
    s.push_str(include_str!("routes.go.inc"));
    s.push_str(include_str!("recovery_client.go.inc"));
    s.push_str(include_str!("recovery_host.go.inc"));
    for &(suffix, owner, name, parameters) in METHODS {
        let native = format!("syntra_sdk_{suffix}");
        let args = h
            .calls
            .get(&native)
            .ok_or_else(|| invalid(format!("missing {native}")))?;
        if args
            .iter()
            .map(|f| f.name.as_str())
            .ne(parameters.split_whitespace())
        {
            return Err(invalid(format!("incompatible parameters to {native}")));
        }
        method(&mut s, &native, owner, name, args)?;
    }
    s.push_str(&exports);
    Ok(s)
}

/// Validate the entire contract before creating any binding files. Packaging
/// (module, legal files, headers, archives) belongs to the parent driver.
pub fn generate(root: &Path, out: &Path) -> io::Result<()> {
    if fs::read_dir(out)?.next().transpose()?.is_some() {
        return Err(invalid("Go output directory must be empty"));
    }
    let src = render(root, &Header::load(root)?)?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out.join("syntra_gen.go"))?
        .write_all(src.as_bytes())
}

// Go-only policies: counted input lifetimes, Go context & callback cookies,
// exact registration snapshot, and conversion to/from public result types.
const GLUE: &str = r#"
import (
	"bytes"
	"context"
	"embed"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"math"
	"net/netip"
	"runtime"
	"runtime/cgo"
	"sort"
	"strings"
	"sync"
	"time"
	"unsafe"
)

// Keep non-Go inputs in go mod vendor; there is no internal Go package.
//go:embed internal/ffi
var _ embed.FS

const maxMethod = 512
const maxFrame = 1 << 20
const maxReply = maxFrame - 128

// Clone to standalone byte-only storage: a caller's []byte can point into a
// Go object with other, unpinned pointers. Rust borrows only during the call.
type buffers struct {
	pins runtime.Pinner
	data [][]byte
}

func (p *buffers) view(b []byte) C.syntra_view_t {
	if len(b) == 0 { return C.syntra_view_t{} }
	b = bytes.Clone(b)
	p.data = append(p.data, b)
	p.pins.Pin(&b[0])
	return C.syntra_view_t{data: (*C.uint8_t)(unsafe.Pointer(&b[0])), len: C.uintptr_t(len(b))}
}

func (p *buffers) release() {
	for _, b := range p.data { clear(b) }
	p.pins.Unpin()
}

func endpoint(scope string, credential []byte, address string, listen bool) (netip.AddrPort, error) {
	if len(address) > 64 || len(scope) > 255 || len(credential) == 0 || len(credential) > 8192 { return netip.AddrPort{}, ErrInvalid }
	a, err := netip.ParseAddrPort(address)
	ip := a.Addr().Unmap()
	if err != nil || a.Addr().Zone() != "" || ip.IsMulticast() || ip.IsUnspecified() || (!listen && a.Port() == 0) { return netip.AddrPort{}, ErrInvalid }
	return a, nil
}

// Handler receives Go-owned bytes. Observe cancellation and return before
// joining Shutdown. Only public RPC codes, not diagnostics, cross the wire.
type Handler func(context.Context, []byte) ([]byte, error)
type handlerTable map[string]Handler

func registrations(src map[string]Handler) (handlerTable, string, error) {
	if len(src) == 0 || len(src) > 64 { return nil, "", ErrInvalid }
	table := make(handlerTable, len(src))
	var keys []string
	for path, fn := range src {
		// Rust checks Core grammar. Never allow one key to encode two entries.
		if fn == nil || len(path) == 0 || len(path) > maxMethod || strings.ContainsAny(path, "\r\n") { return nil, "", ErrInvalid }
		table[path] = fn
		keys = append(keys, path)
	}
	sort.Strings(keys)
	return table, strings.Join(keys, "\n"), nil
}

// Addr includes the port assigned at bind time.
func (s Server) Addr() netip.AddrPort { return s.addr }

// ReadinessError reports a terminal readiness state; the client still needs Shutdown.
type ReadinessError struct { State State }
func (e ReadinessError) Error() string { return fmt.Sprintf("syntra: interactive connection did not become ready (state %d)", e.State) }

func sdkError(rc C.int32_t) error {
	switch rc {
	case C.SYNTRA_OK: return nil
	case C.SYNTRA_SDK_CANCELLED: return context.Canceled
	case C.SYNTRA_SDK_DEADLINE: return context.DeadlineExceeded
	default: return NativeError(rc)
	}
}

func (e RPCError) Error() string { return fmt.Sprintf("syntra: RPC error %d", int32(e)) }
func (e RPCError) Is(other error) bool {
	switch other {
	case context.DeadlineExceeded: return e == RPCDeadlineExceeded
	case context.Canceled: return e == RPCCancelled
	case RPCUnknown: return e < RPCCancelled || e > RPCUnauthenticated
	}
	return false
}

type publicRPCError struct {
	RPCError
	text string
}

func (e publicRPCError) Unwrap() error { return e.RPCError }

// NewPublicRPCError opts a directly returned RPC callback error into public
// wire text. Use only text safe for this recipient, never private diagnostics.
// The text must be UTF-8, at most 4096 bytes and contain no control characters.
// Invalid text or wrapping the error retains code-only behavior. Error() is
// always code-only, and existing callback-specific code rules still apply.
func NewPublicRPCError(code RPCError, text string) error {
	if code < RPCCancelled || code > RPCUnauthenticated || len(text) == 0 || len(text) > 4096 {
		return code
	}
	return publicRPCError{code, text}
}

func publicRPCText(err error, code RPCError) string {
	// Unlike code matching, text selection does not traverse wrappers or call As.
	if e, ok := err.(publicRPCError); ok && e.RPCError == code { return e.text }
	return ""
}

func handlerRPCStatus(err error, fallback RPCError) (RPCError, string) {
	var code RPCError
	switch {
	case errors.As(err, &code) && code >= RPCCancelled && code <= RPCUnauthenticated:
		return code, publicRPCText(err, code)
	case errors.Is(err, context.Canceled): return RPCCancelled, ""
	case errors.Is(err, context.DeadlineExceeded): return RPCDeadlineExceeded, ""
	default: return fallback, ""
	}
}

func (s Server) completeRPC(token C.uint64_t, code RPCError, result []byte, text string) {
	if code != 0 && text != "" { s.completeStatus(token, code, text); return }
	s.complete(token, code, result)
}

func timeout(ctx context.Context) (C.uint32_t, error) {
	if ctx == nil { return 0, ErrInvalid }
	if err := ctx.Err(); err != nil { return 0, err }
	deadline, ok := ctx.Deadline()
	if !ok { return 0, nil } // zero selects Rust's bounded default
	left := time.Until(deadline)
	if left <= 0 { return 0, context.DeadlineExceeded }
	return C.uint32_t(min(1 + (left-1)/time.Millisecond, math.MaxUint32)), nil
}

type probeContext struct { context.Context }
type cancelCookie struct { stop context.CancelFunc }

// Never delete a handle of another kind. Value/Delete panic on stale handles.
func handleValue[T any](raw C.uintptr_t) (v T, ok bool) {
	defer func() { recover() }()
	v, ok = cgo.Handle(raw).Value().(T)
	return
}
func deleteHandle(raw C.uintptr_t) {
	defer func() { recover() }()
	cgo.Handle(raw).Delete()
}

func probeStatus(h C.uintptr_t) (rc C.int32_t) {
	rc = C.SYNTRA_SDK_CANCELLED
	defer func() { recover() }() // even a caller-defined Context cannot unwind into C
	ctx, ok := handleValue[probeContext](h)
	if !ok || ctx.Context == nil { return }
	switch ctx.Err() {
	case nil: return C.SYNTRA_OK
	case context.DeadlineExceeded: return C.SYNTRA_SDK_DEADLINE
	default: return C.SYNTRA_SDK_CANCELLED
	}
}

func serveOne(server Server, token C.uint64_t, ctx context.Context, fn Handler, b []byte) {
	// Leave the fallback intact until both user execution and error conversion
	// have returned. The defer also acknowledges runtime.Goexit and panic(nil).
	code, result, text := RPCInternal, []byte(nil), ""
	defer func() { recover(); server.completeRPC(token, code, result, text) }()
	if ctx.Err() != nil { code = RPCCancelled; return }
	if fn == nil { code = RPCPermissionDenied; return }
	data, err := fn(ctx, b)
	if err != nil {
		code, text = handlerRPCStatus(err, RPCInternal)
	} else if len(data) > maxReply { code = RPCResourceExhausted
	} else { code, result = 0, data }
}

"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_same_typed_config_fields_in_the_wrong_order() {
        for record in [CLIENT, SERVER, "syntra_gateway_config_t"] {
            let mut h = Header::load(Path::new(".")).unwrap();
            let fields = h.records.get_mut(record).unwrap();
            // Swap the pin/private key and credential: identical C types, different trust inputs.
            assert_eq!(fields[2].ty, fields[3].ty);
            fields.swap(2, 3);
            assert_eq!(
                types(&h, &mut String::new()).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{record}"
            );
        }
    }

    // Run the rustc --test binary from the repository root. Use the real
    // contracts; the generator tests must not require a Go tree or archives.
    #[test]
    fn rejects_sdk_drift_before_emitting_source() {
        let root = Path::new(".");
        render(root, &Header::load(root).unwrap()).unwrap();
        for change in [
            "argument-order",
            "gateway-method-order",
            "notification-counter-order",
            "media-progress-order",
            "fractional-rate-order",
            "download-path-order",
            "pointer",
            "callback",
            "config",
            "extra-call",
        ] {
            let mut h = Header::load(root).unwrap();
            match change {
                "argument-order" => h.calls.get_mut("syntra_sdk_call").unwrap().swap(1, 2),
                "gateway-method-order" => h
                    .records
                    .get_mut("syntra_gateway_config_t")
                    .unwrap()
                    .swap(4, 5),
                "notification-counter-order" => h
                    .records
                    .get_mut("syntra_managed_result_t")
                    .unwrap()
                    .swap(3, 4),
                "media-progress-order" => {
                    h.records.get_mut("syntra_progress_t").unwrap().swap(1, 2)
                }
                "fractional-rate-order" => h
                    .records
                    .get_mut("syntra_tcp_fractional_attempt_limits_t")
                    .unwrap()
                    .swap(0, 1),
                "download-path-order" => h.calls.get_mut("syntra_sdk_download").unwrap().swap(2, 4),
                "pointer" => h.calls.get_mut("syntra_sdk_open").unwrap()[1].ty = "uint64_t".into(),
                "callback" => h
                    .callbacks
                    .get_mut("syntra_sdk_start_fn")
                    .unwrap()
                    .1
                    .pop()
                    .map(drop)
                    .unwrap(),
                "config" => h.records.get_mut(SERVER).unwrap().push(Field {
                    name: "unknown".into(),
                    ty: "uint32_t".into(),
                }),
                _ => {
                    h.calls.insert("syntra_sdk_other".into(), Vec::new());
                }
            }
            assert_eq!(
                render(root, &h).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{change}"
            );
        }
    }
}

const START: &str = r#"	if id == 0 || token == 0 || method.len == 0 || method.len > maxMethod || method.data == nil || payload.len > maxFrame || (payload.len != 0 && payload.data == nil) { return 0 }
	if p, ok := handleValue[providerDispatch](h); ok { return startProvider(p, id, token, method, payload) }
	tables, ok := handleValue[dispatchTables](h)
	if !ok { return 0 }
	path := C.GoStringN((*C.char)(unsafe.Pointer(method.data)), C.int(method.len))
	parent := context.Background()
	table := tables.ordinary
	if table == nil {
		var peer C.uint64_t
		if C.syntra_sdk_dispatch_peer(id, token, &peer) != C.SYNTRA_OK { return 0 }
		table = tables.bootstrap
		if peer != 0 {
			var handle [8]byte
			binary.BigEndian.PutUint64(handle[:], uint64(peer))
			parent = context.WithValue(parent, returningPeerKey{}, handle)
			table = tables.returning
		}
	}
	b := C.GoBytes(unsafe.Pointer(payload.data), C.int(payload.len))
	ctx, stop := context.WithCancel(parent)
	cookie := cgo.NewHandle(cancelCookie{stop})
	go serveOne(Server{id: id}, token, ctx, table[path], b)
	return C.uintptr_t(cookie)
"#;
