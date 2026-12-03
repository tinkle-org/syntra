//! Client lifecycle controls and bounded, callback-free transfer handles.
use super::*;
use transfer::{syntra_manifest_t, syntra_progress_t, text, Direction, DownloadOutput, Worker};

/// Snapshot the selected lane without starting it.
///
/// # Safety
/// `out` must be aligned, writable and exclusive for this call.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_lane_status(
    id: u64,
    n: u32,
    out: *mut syntra_lane_status_t,
) -> i32 {
    boundary(|| unsafe {
        write(out, Default::default())?;
        out.write(lookup(id)?.status(lane(n)?)?.into());
        Ok(OK)
    })
}

/// Signal the existing managed lifecycle controller, without joining or replay.
#[no_mangle]
pub extern "C" fn syntra_sdk_client_control(id: u64, action: u32) -> i32 {
    boundary(|| {
        let owner = lookup(id)?;
        let s = owner.state.lock().map_err(|_| INTERNAL)?;
        control(s.live()?.ok_or(EMPTY)?, action)
    })
}

/// Submit one raw RPC on the media lane.
///
/// # Safety
/// Same borrowed views, exclusive outputs and probe contract as `syntra_sdk_call`.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_call_bulk(
    id: u64,
    method: syntra_view_t,
    payload: syntra_view_t,
    timeout_ms: u32,
    ctx: usize,
    probe: Probe,
    rpc_code: *mut i32,
    result: *mut syntra_bytes_t,
) -> i32 {
    // SAFETY: forwards the same borrowed inputs and exclusive outputs.
    unsafe {
        sdk_call(
            Lane::Media,
            id,
            method,
            payload,
            timeout_ms,
            ctx,
            probe,
            rpc_code,
            result,
        )
    }
}

// Hold the owner lock through successful admission so shutdown cannot miss a
// worker. No disk I/O or callback runs on this thread while holding the lock.
fn start(id: u64, spec: syntra_manifest_t, path: String, direction: Direction) -> AbiResult<u64> {
    let spec = spec.checked()?;
    let owner = lookup(id)?;
    let mut s = owner.state.lock().map_err(|_| INTERNAL)?;
    let lane = s.live()?.ok_or(EMPTY)?;
    if s.transfers.len() >= 2 {
        return Err(BUSY);
    }
    let token = fresh()?;
    let worker = Worker::start(lane.clone(), spec, path, direction)?;
    s.transfers.insert(token, worker);
    Ok(token)
}

/// Start or explicitly resume a pinned upload.
///
/// # Safety
/// `spec` and `path` are immutable live inputs; `out` is writable, aligned and
/// exclusive. No foreign memory is retained.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_upload(
    id: u64,
    spec: *const syntra_manifest_t,
    path: syntra_view_t,
    out: *mut u64,
) -> i32 {
    boundary(|| unsafe {
        write(out, 0)?;
        let token = start(
            id,
            *spec.as_ref().ok_or(INVALID)?,
            text(path, 4096)?,
            Direction::Upload,
        )?;
        out.write(token);
        Ok(OK)
    })
}

/// Start or explicitly resume a pinned download and export to a new staging file.
///
/// # Safety
/// Same pointer contract as upload; all path and scope views end at return.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_download(
    id: u64,
    spec: *const syntra_manifest_t,
    database: syntra_view_t,
    scope: syntra_view_t,
    destination: syntra_view_t,
    out: *mut u64,
) -> i32 {
    boundary(|| unsafe {
        write(out, 0)?;
        let token = start(
            id,
            *spec.as_ref().ok_or(INVALID)?,
            text(database, 4096)?,
            Direction::Download {
                scope: text(scope, 1024)?,
                output: DownloadOutput::File(text(destination, 4096)?),
            },
        )?;
        out.write(token);
        Ok(OK)
    })
}

/// Snapshot a transfer's progress and retained terminal RPC code, if any.
///
/// # Safety
/// Outputs must be aligned, writable, live and disjoint.
#[no_mangle]
pub unsafe extern "C" fn syntra_sdk_transfer_status(
    id: u64,
    token: u64,
    progress: *mut syntra_progress_t,
    rpc_code: *mut i32,
) -> i32 {
    boundary(|| unsafe {
        write(progress, Default::default())?;
        write(rpc_code, 0)?;
        let owner = lookup(id)?;
        let mut s = owner.state.lock().map_err(|_| INTERNAL)?;
        s.live()?;
        let worker = s.transfers.get_mut(&token).ok_or(STALE)?;
        let result = worker.joined();
        progress.write(worker.progress()?);
        rpc_code.write(result.ok_or(EMPTY)??);
        Ok(OK)
    })
}

/// Request cooperative cancellation. Completion already won is not rewritten.
#[no_mangle]
pub extern "C" fn syntra_sdk_transfer_cancel(id: u64, token: u64) -> i32 {
    boundary(|| {
        let owner = lookup(id)?;
        let s = owner.state.lock().map_err(|_| INTERNAL)?;
        s.live()?;
        s.transfers.get(&token).ok_or(STALE)?.cancel();
        Ok(OK)
    })
}

/// Release a joined result; a running worker stays owned until it terminates.
#[no_mangle]
pub extern "C" fn syntra_sdk_transfer_release(id: u64, token: u64) -> i32 {
    boundary(|| {
        let owner = lookup(id)?;
        let mut s = owner.state.lock().map_err(|_| INTERNAL)?;
        // Do not fence disposal of another terminal result after a worker panic.
        if s.closing {
            return Err(CLOSED);
        }
        let result = s
            .transfers
            .get_mut(&token)
            .ok_or(STALE)?
            .joined()
            .ok_or(EMPTY)?;
        s.failed |= result.is_err();
        s.transfers.remove(&token);
        Ok(OK)
    })
}
