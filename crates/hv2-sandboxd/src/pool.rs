//! A pool of sandboxes restored before anyone asked for them.
//!
//! Most of what a create waits for is the same for every sandbox of a
//! template: restore the template's guest, and wait for its agent to answer
//! and take a fresh clock and random seed. Measured on this node, that is all
//! but a millisecond or so of a create. None of it depends on who is asking.
//!
//! With `--warm-pool N` the node keeps N such guests ready: restored, their
//! agent answered and reseeded, and then put in standby, where they use no
//! CPU. A create of the base template takes one, wakes it and gives it what is
//! its own -- an ID, a token, its network, mounts and environment. Another is
//! restored in its place in the background.
//!
//! # What a spare is and is not
//!
//! - Each spare is restored and reseeded on its own, so two sandboxes handed
//!   out from the pool share no random state, exactly as two created without
//!   it do not.
//! - A spare holds its guest's memory, over and above `--capacity`: a node
//!   with a pool of N can hold N more guests than it admits.
//! - Only the base template has spares, and only a plain create takes one. A
//!   create from another template or a snapshot, a resume, a fork, and a
//!   sandbox with a disk (which cold-boots) all take the path they did.
//! - When the pool is empty a create restores a guest as before. The pool
//!   changes how long a create takes, never whether it works.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hv2_agent::AgentVM;

use super::{new_vm, sizes_of, AppState, NetDevice, Sizes, StartupVmCleanup};

/// The template spares are restored from.
pub(crate) const TEMPLATE: &str = "base";

/// Pre-accepted `net.sock` stream held by a warm wasm spare on a `--network`
/// node until a sandbox claims it and attaches its real gateway.
#[cfg(target_os = "linux")]
pub(crate) struct WasmSpareNet {
    stream: Option<tokio::net::UnixStream>,
    socket: PathBuf,
    run_dir: PathBuf,
}

#[cfg(target_os = "linux")]
impl WasmSpareNet {
    /// Hand the accepted stream and cleanup paths off to the live sandbox
    /// carrier so dropping `self` does not unlink the active socket.
    pub(crate) fn into_parts(mut self) -> Option<(tokio::net::UnixStream, PathBuf, PathBuf)> {
        let stream = self.stream.take()?;
        let socket = std::mem::take(&mut self.socket);
        let run_dir = std::mem::take(&mut self.run_dir);
        Some((stream, socket, run_dir))
    }
}

#[cfg(target_os = "linux")]
impl Drop for WasmSpareNet {
    fn drop(&mut self) {
        if !self.socket.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.socket);
        }
        if !self.run_dir.as_os_str().is_empty() {
            let _ = std::fs::remove_dir(&self.run_dir);
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) struct WasmSpareNet;

/// A guest restored and answering, waiting in standby for an identity.
pub(crate) struct Spare {
    pub(crate) vm: Arc<AgentVM>,
    pub(crate) nic: Option<NetDevice>,
    pub(crate) wasm_net: Option<WasmSpareNet>,
    pub(crate) cleanup: StartupVmCleanup,
    /// The snapshot it was restored from: a spare of a template that has
    /// since been replaced is not handed out.
    snapshot: PathBuf,
    with_nic: bool,
}

#[derive(Default)]
pub(crate) struct Pool {
    spares: parking_lot::Mutex<VecDeque<Spare>>,
    refill: tokio::sync::Notify,
    /// Creates that took a spare.
    handed_out: AtomicU64,
    /// Creates a spare would have served, had one been ready.
    missed: AtomicU64,
}

impl Pool {
    /// How many spares are ready, how many were handed out, and how many
    /// creates found the pool empty.
    pub(crate) fn counts(&self) -> (usize, u64, u64) {
        (
            self.spares.lock().len(),
            self.handed_out.load(Ordering::Relaxed),
            self.missed.load(Ordering::Relaxed),
        )
    }
}

/// A spare for a plain create of `template_id`, awake, if one is ready.
pub(crate) async fn take(state: &AppState, template_id: &str, with_nic: bool) -> Option<Spare> {
    if state.opts.warm_pool == 0 || template_id != TEMPLATE {
        return None;
    }
    let current = state
        .templates
        .read()
        .get(TEMPLATE)
        .map(|template| template.snapshot.clone());
    loop {
        let spare = state.pool.spares.lock().pop_front();
        state.pool.refill.notify_one();
        let Some(spare) = spare else {
            state.pool.missed.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        // Restored from a template since replaced, or without the device this
        // sandbox needs: dropped, which stops it, and the next one tried.
        if current.as_ref() != Some(&spare.snapshot) || spare.with_nic != with_nic {
            continue;
        }
        match spare.vm.wake().await {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!("a spare sandbox was no longer in standby; discarding");
                continue;
            }
            Err(e) => {
                tracing::warn!("a spare sandbox could not be woken: {e}");
                continue;
            }
        }
        state.pool.handed_out.fetch_add(1, Ordering::Relaxed);
        return Some(spare);
    }
}

/// Restore one guest of the base template and leave it in standby.
async fn warm(state: &Arc<AppState>, number: u64) -> Result<Spare, String> {
    if let Some(proc_cfg) = state.process.as_ref().filter(|_| super::is_wasm(state)) {
        return warm_wasm(state, proc_cfg, number).await;
    }
    let template = state
        .templates
        .read()
        .get(TEMPLATE)
        .cloned()
        .ok_or("the base template is not ready")?;
    let initrd = state
        .initrds
        .read()
        .get(TEMPLATE)
        .cloned()
        .unwrap_or_else(|| state.opts.initrd.clone());
    let sizes = sizes_of(state, TEMPLATE);
    let sized;
    let opts = if sizes == Sizes::of(&state.opts) {
        &state.opts
    } else {
        sized = sizes.applied(&state.opts);
        &sized
    };
    let with_nic = state.opts.network;
    let (vm, nic) = new_vm(
        opts,
        Some(&initrd),
        &format!("spare-{number}"),
        super::TEMPLATE_CID,
        with_nic.then_some(super::TEMPLATE_MAC),
        None,
    )
    .await?;
    let vm = Arc::new(vm);
    let mut cleanup = StartupVmCleanup::new(Arc::clone(&vm));
    if let Err(e) = vm
        .launch_from_snapshot_prefaulted(&template.snapshot, &template.working_set)
        .await
    {
        cleanup.stop().await;
        return Err(format!("launching: {e}"));
    }
    // Its own clock and random seed now, so the sandbox it becomes shares
    // neither with its siblings; and the proof its agent answers.
    if let Err(e) = vm.after_restore(state.opts.ready_timeout).await {
        cleanup.stop().await;
        return Err(format!("the guest never became ready: {e}"));
    }
    if let Err(e) = vm.standby().await {
        cleanup.stop().await;
        return Err(format!("standby: {e}"));
    }
    Ok(Spare {
        vm,
        nic,
        wasm_net: None,
        cleanup,
        snapshot: template.snapshot.clone(),
        with_nic,
    })
}

/// Restore one wasm machine of the base template and leave it in standby.
#[cfg(target_os = "linux")]
async fn warm_wasm(
    state: &Arc<AppState>,
    proc_cfg: &super::process_backend::ProcessConfig,
    number: u64,
) -> Result<Spare, String> {
    let template = state
        .templates
        .read()
        .get(TEMPLATE)
        .cloned()
        .ok_or("the base template is not ready")?;
    let kernel = state
        .initrds
        .read()
        .get(TEMPLATE)
        .cloned()
        .ok_or("the base wasm kernel is not ready")?;
    let sizes = sizes_of(state, TEMPLATE);
    let with_nic = state.opts.network;
    let run_dir = super::process_backend::next_wasm_run_dir(proc_cfg);

    let (net_socket, accept_task) = if with_nic {
        super::process_backend::make_owner_only_dir(&run_dir)?;
        let socket = run_dir.join("net.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).map_err(|e| {
            let _ = std::fs::remove_dir(&run_dir);
            format!(
                "binding the spare's network socket {}: {e}",
                socket.display()
            )
        })?;
        let accept = tokio::spawn(async move {
            let (stream, _) = listener
                .accept()
                .await
                .map_err(|e| format!("accepting the spare's network link: {e}"))?;
            drop(listener);
            Ok::<_, String>(stream)
        });
        (Some(socket), Some(accept))
    } else {
        (None, None)
    };

    let started = super::process_backend::start_sandbox(
        proc_cfg,
        &format!("spare-{number}"),
        std::path::Path::new(&kernel),
        1,
        sizes.memory_mb,
        state.opts.ready_timeout,
        net_socket.as_deref(),
        Some(&template.snapshot),
        None,
        Some(&run_dir),
        None,
    )
    .await;
    let vm = match started {
        Ok(vm) => vm,
        Err(e) => {
            if let Some(task) = accept_task {
                task.abort();
            }
            if let Some(socket) = &net_socket {
                let _ = std::fs::remove_file(socket);
            }
            let _ = std::fs::remove_dir(&run_dir);
            return Err(format!("restoring wasm spare: {e}"));
        }
    };
    let vm = Arc::new(vm);
    let mut cleanup = StartupVmCleanup::new(Arc::clone(&vm));

    let wasm_net = match (net_socket, accept_task) {
        (Some(socket), Some(task)) => {
            let accepted = tokio::time::timeout(Duration::from_secs(5), task).await;
            let stream = match accepted {
                Ok(Ok(Ok(stream))) => stream,
                Ok(Ok(Err(e))) => {
                    let _ = std::fs::remove_file(&socket);
                    let _ = std::fs::remove_dir(&run_dir);
                    cleanup.stop().await;
                    return Err(e);
                }
                Ok(Err(e)) => {
                    let _ = std::fs::remove_file(&socket);
                    let _ = std::fs::remove_dir(&run_dir);
                    cleanup.stop().await;
                    return Err(format!("spare network accept task failed: {e}"));
                }
                Err(_) => {
                    let _ = std::fs::remove_file(&socket);
                    let _ = std::fs::remove_dir(&run_dir);
                    cleanup.stop().await;
                    return Err("the wasm spare never connected to its network socket".to_string());
                }
            };
            Some(WasmSpareNet {
                stream: Some(stream),
                socket,
                run_dir,
            })
        }
        _ => None,
    };

    if let Err(e) = vm.after_restore(state.opts.ready_timeout).await {
        cleanup.stop().await;
        return Err(format!("resetting the wasm spare: {e}"));
    }
    if let Err(e) = vm.standby().await {
        cleanup.stop().await;
        return Err(format!("standby: {e}"));
    }
    Ok(Spare {
        vm,
        nic: None,
        wasm_net,
        cleanup,
        snapshot: template.snapshot.clone(),
        with_nic,
    })
}

#[cfg(not(target_os = "linux"))]
async fn warm_wasm(
    _state: &Arc<AppState>,
    _proc_cfg: &super::process_backend::ProcessConfig,
    _number: u64,
) -> Result<Spare, String> {
    Err("--backend wasm requires Linux".to_string())
}

/// Keep `--warm-pool` spares ready for as long as the node runs.
pub(crate) async fn keep_full(state: Arc<AppState>) {
    let target = state.opts.warm_pool;
    if target == 0 {
        return;
    }
    let mut number = 0u64;
    loop {
        while state.pool.spares.lock().len() < target {
            number += 1;
            match warm(&state, number).await {
                Ok(spare) => state.pool.spares.lock().push_back(spare),
                Err(e) => {
                    // The template may not exist yet, or the node may be out
                    // of memory: try again, without spinning.
                    tracing::debug!("warming a spare sandbox: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
        // A take asks for a refill; the timeout covers a spare that was
        // dropped as stale without anyone asking.
        let _ = tokio::time::timeout(Duration::from_secs(5), state.pool.refill.notified()).await;
    }
}
