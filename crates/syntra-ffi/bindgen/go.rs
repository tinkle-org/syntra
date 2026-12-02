//! Go target for the blocking SDK ABI. The projections below describe what C
//! cannot: Go receiver names, field grouping, and the meaning of counted bytes.
#[path = "go_header.rs"]
mod header;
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
    for name in ["Enrollment", "ClientConfig", "ServerConfig"] {
        s.push_str(&format!("func ({name}) Format(w fmt.State, _ rune) {{ fmt.Fprint(w, \"syntra.{name}{{redacted}}\") }}\n"));
    }
    for (record, expected) in [
        ("syntra_view_t", "const uint8_t * data;uintptr_t len"),
        ("syntra_bytes_t", "uint8_t * data;uintptr_t len"),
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
            s.push_str("\n// Status is an interactive lane snapshot, not a readiness guarantee.\ntype Status struct {\n");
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
        ("SYNTRA_SDK_CANCELLED", -20),
        ("SYNTRA_SDK_DEADLINE", -21),
        ("SYNTRA_SDK_NOT_READY", -22),
    ] {
        if h.number(name)? != value {
            return Err(invalid(format!("incompatible {name}")));
        }
    }
    s.push_str("\n// State identifies an interactive lane lifecycle state.\ntype State uint32\n\nconst (\n");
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
    (
        "listen",
        "Server",
        "Listen",
        "config handlers start finish_cookie drop_owner id port",
    ),
    ("status", "Client", "Status", "id status"),
    ("ready", "Client", "WaitReady", "id ctx probe status"),
    (
        "call",
        "Client",
        "Call",
        "id method payload timeout_ms ctx probe rpc_code result",
    ),
    ("complete", "Server", "complete", "id token rpc_code result"),
    ("client_close", "Client", "Shutdown", "id ctx probe"),
    ("server_close", "Server", "Shutdown", "id ctx probe"),
];

fn method(s: &mut String, native: &str, owner: &str, name: &str, args: &[Field]) -> io::Result<()> {
    let has = |n: &str| args.iter().any(|f| f.name == n);
    let ctor = has("config");
    let completion = has("token");
    let listener = has("handlers");
    let call = has("payload");
    let mut params = Vec::new();
    if has("ctx") {
        params.push("ctx context.Context".into());
    }
    if ctor {
        params.push(format!("cfg {owner}Config"));
    }
    let mut actuals = Vec::new();
    let mut locals = String::new();
    for f in args {
        let (ty, expr) = match f.name.as_str() {
            "config" if listener => ("const syntra_listener_config_t *", "&config"),
            "config" => ("const syntra_managed_config_t *", "&config"),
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
        "Listen" => (
            format!(" (*{owner}, error)"),
            "nil, ",
            "binds the endpoint and snapshots its exact method registrations.",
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
        "complete" => (String::new(), "", ""),
        "WaitReady" => (
            " error".into(),
            "",
            "waits for authentication, terminal failure, or context cancellation.",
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
        s.push_str(&format!("\t{addr}, err := endpoint(&cfg.Enrollment, cfg.Address, {listener})\n\tif err != nil {{ return nil, err }}\n"));
        if listener {
            s.push_str("\ttable, methods, err := registrations(cfg.Handlers)\n\tif err != nil { return nil, err }\n\tconfig := cfg.marshal(&p, methods)\n\thandlers := cgo.NewHandle(table)\n");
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

fn render(root: &Path, h: &Header) -> io::Result<String> {
    let mut s = String::from("// Code generated by Syntra bindgen. DO NOT EDIT.\n//go:build linux && cgo && (amd64 || arm64)\n\n// Package syntra serves and calls opaque RPCs over Rust-managed returning TCP.\npackage syntra\n\n/*\n");
    for arch in ["amd64", "arm64"] {
        s.push_str(&format!("#cgo {arch} LDFLAGS: ${{SRCDIR}}/internal/ffi/libsyntra_linux_{arch}.a -lgcc_s -lutil -lrt -lpthread -lm -ldl\n"));
    }
    s.push_str("#include \"internal/ffi/syntra_go.h\"\n");
    let mut exports = String::new();
    if h.callbacks.len() != 3 {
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
            "drop_owner" => "\tif _, ok := handleValue[handlerTable](h); ok { deleteHandle(h) }\n",
            _ => return Err(invalid(format!("unknown Go callback {name}"))),
        });
        exports.push_str("}\n");
    }
    s.push_str("*/\nimport \"C\"\n");
    s.push_str(GLUE);
    types(h, &mut s)?;
    constants(root, h, &mut s)?;
    if h.calls.len() != METHODS.len() + 1 || !h.calls.contains_key("syntra_free") {
        return Err(invalid("unexpected SDK functions or missing syntra_free"));
    }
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
	"errors"
	"fmt"
	"math"
	"net/netip"
	"runtime"
	"runtime/cgo"
	"sort"
	"strings"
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

func endpoint(e *Enrollment, address string, listen bool) (netip.AddrPort, error) {
	if len(address) > 64 || len(e.Scope) > 255 || len(e.Credential) == 0 || len(e.Credential) > 8192 { return netip.AddrPort{}, ErrInvalid }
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
	code, result := RPCInternal, []byte(nil)
	defer func() { recover(); server.complete(token, code, result) }()
	if ctx.Err() != nil { code = RPCCancelled; return }
	if fn == nil { code = RPCPermissionDenied; return }
	data, err := fn(ctx, b)
	if err != nil {
		var public RPCError
		switch {
		case errors.As(err, &public) && public >= RPCCancelled && public <= RPCUnauthenticated: code = public
		case errors.Is(err, context.Canceled): code = RPCCancelled
		case errors.Is(err, context.DeadlineExceeded): code = RPCDeadlineExceeded
		}
	} else if len(data) > maxReply { code = RPCResourceExhausted
	} else { code, result = 0, data }
}

"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_same_typed_config_fields_in_the_wrong_order() {
        for record in [CLIENT, SERVER] {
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
        for change in [
            "argument-order",
            "pointer",
            "callback",
            "config",
            "extra-call",
        ] {
            let mut h = Header::load(root).unwrap();
            match change {
                "argument-order" => h.calls.get_mut("syntra_sdk_call").unwrap().swap(1, 2),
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
	table, ok := handleValue[handlerTable](h)
	if !ok { return 0 }
	path := C.GoStringN((*C.char)(unsafe.Pointer(method.data)), C.int(method.len))
	b := C.GoBytes(unsafe.Pointer(payload.data), C.int(payload.len))
	ctx, stop := context.WithCancel(context.Background())
	cookie := cgo.NewHandle(cancelCookie{stop})
	go serveOne(Server{id: id}, token, ctx, table[path], b)
	return C.uintptr_t(cookie)
"#;
