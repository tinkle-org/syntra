use super::{invalid, Header};
use std::io;

pub(super) const CALLS: &[(&str, &str)] = &[
    ("open_recovery", "const syntra_managed_config_t * config;const syntra_sdk_recovery_config_t * recovery;uintptr_t cookie;syntra_sdk_recovery_work_fn work;syntra_sdk_drop_fn drop_owner;uint64_t * id"),
    ("open_tcp_recovery_empty_hello", "const syntra_managed_config_t * config;const syntra_tcp_route_policy_t * policy;const syntra_sdk_recovery_config_t * recovery;uintptr_t cookie;syntra_sdk_recovery_work_fn work;syntra_sdk_drop_fn drop_owner;uint64_t * id"),
    ("recovery_status", "uint64_t id;syntra_sdk_recovery_status_t * out"),
];

pub(super) fn preamble(h: &Header) -> io::Result<&'static str> {
    for (record, layout) in [
        ("config", "syntra_view_t principal_scope;syntra_view_t stable_stream;syntra_view_t selector"),
        ("request", "uint32_t operation;uint64_t connection_generation;uint64_t generation;uint64_t expected_generation;syntra_view_t principal_scope;syntra_view_t stable_stream;syntra_view_t checkpoint;syntra_view_t predecessor;syntra_view_t data"),
        ("output", "uint64_t generation;uint8_t * checkpoint;uintptr_t checkpoint_capacity;uintptr_t checkpoint_len;uint8_t * state;uintptr_t state_capacity;uintptr_t state_len"),
        ("status", "uint32_t state;uint32_t failure;int32_t rpc_code;uint64_t generation"),
    ] {
        let name = format!("syntra_sdk_recovery_{record}_t");
        if h.record(&name)?.iter().map(|f| format!("{} {}", f.ty, f.name)).ne(layout.split(';')) {
            return Err(invalid(format!("incompatible {name}")));
        }
    }
    let (ret, args) = h
        .callbacks
        .get("syntra_sdk_recovery_work_fn")
        .ok_or_else(|| invalid("missing recovery callback"))?;
    if ret != "int32_t"
        || args.iter().map(String::as_str).ne([
            "uintptr_t",
            "syntra_sdk_recovery_request_t",
            "syntra_sdk_recovery_output_t *",
        ])
    {
        return Err(invalid("incompatible recovery callback"));
    }
    for (name, n) in [
        ("LOAD", 1),
        ("COMMIT", 2),
        ("RESTORE", 3),
        ("APPLY", 4),
        ("ABSENT", 1),
        ("UNAVAILABLE", 2),
        ("CORRUPT", 3),
        ("CONFLICT", 4),
        ("COMMIT_UNKNOWN", 5),
        ("OVER_LIMIT", 6),
    ] {
        if h.number(&format!("SYNTRA_GO_RECOVERY_{name}"))? != n {
            return Err(invalid(format!("incompatible recovery constant {name}")));
        }
    }
    Ok("extern int32_t syntraGoRecoveryWork(uintptr_t, syntra_sdk_recovery_request_t, syntra_sdk_recovery_output_t *);\nextern void syntraGoRecoveryDrop(uintptr_t);\n")
}
