use super::{invalid, Header};
use std::io;

pub(super) const CALLS: &[(&str, &str)] = &[
    ("provider_gateway_recovery", "const syntra_provider_gateway_config_t * config;uintptr_t handlers;syntra_sdk_start_fn start;syntra_sdk_drop_fn finish_cookie;syntra_sdk_drop_fn drop_owner;syntra_sdk_host_recovery_work_fn work;uint64_t * id;uint16_t * port"),
    ("host_recovery_publish", "uint64_t id;syntra_view_t principal;syntra_view_t identity;uint64_t generation;syntra_view_t predecessor;syntra_view_t checkpoint;syntra_view_t data;int32_t * out"),
];

pub(super) fn preamble(header: &Header) -> io::Result<&'static str> {
    for (name, layout) in [
        ("syntra_sdk_host_recovery_request_t", "uint32_t operation;uint32_t hook;uint32_t wait_ms;uint32_t server_key_id;uint32_t max_batches;uint32_t max_entry_total_bytes;uint32_t max_entry_bytes;uint32_t index;uint32_t snapshot_pages;uint32_t snapshot_page_bytes;uint64_t connection;uint64_t handle;uint64_t epoch;uint64_t generation;syntra_view_t scope;syntra_view_t principal;syntra_view_t identity;syntra_view_t boundary;syntra_view_t checkpoint;syntra_view_t marker;syntra_view_t snapshot_key;syntra_view_t snapshot_boundary;syntra_provider_peer_t peer"),
        ("syntra_sdk_host_recovery_result_t", "uint64_t generation;uint32_t pages;uint32_t page_bytes;uint8_t * data;uintptr_t capacity;uintptr_t used"),
    ] {
        if header.record(name)?.iter().map(|f| format!("{} {}", f.ty, f.name)).ne(layout.split(';')) {
            return Err(invalid(format!("incompatible {name}")));
        }
    }
    let (ret, args) = header
        .callbacks
        .get("syntra_sdk_host_recovery_work_fn")
        .ok_or_else(|| invalid("missing host recovery callback"))?;
    if ret != "int32_t"
        || args.iter().map(String::as_str).ne([
            "uintptr_t",
            "syntra_sdk_host_recovery_request_t",
            "syntra_sdk_host_recovery_result_t *",
        ])
    {
        return Err(invalid("incompatible host recovery callback"));
    }
    Ok("extern int32_t syntraGoRecoverySource(uintptr_t, syntra_sdk_host_recovery_request_t, syntra_sdk_host_recovery_result_t *);\n")
}
