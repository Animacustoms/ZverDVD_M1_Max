//! Implementations, one module per area of the console API.
//!
//! Adding an API: write an `extern "system"` function named exactly like
//! the import, then list it with `hle_export!` in the module's `module()`.
//! Run `victory census` over your titles to see what is still missing.
//!
//! Planned areas (driven by census results, not by completeness):
//! `thread` (TLS callbacks for title threads), `xaudio2`.

#[cfg(windows)]
pub mod apu;
pub mod audio;
pub mod d3d12x;
pub mod display;
pub mod dsp;
#[cfg(windows)]
pub mod dstorage;
#[cfg(windows)]
pub mod fidelityfx;
#[cfg(windows)]
pub mod files;
pub mod gameinput;
pub mod kernel;
#[cfg(windows)]
pub mod lifecycle;
#[cfg(windows)]
pub mod media;
#[cfg(windows)]
pub mod net;
pub mod priority;
pub mod read_stats;
pub mod rpcrt4;
/// mac (`VICTORY_SLEEP_DIRECT=audio|1|log`, off by default; from WinMac
/// ab1d7f8): the title's `Sleep` without Wine's yield.
pub mod sleep_direct;
// mac (`VICTORY_SLEEP_ZERO=1`, off by default, log only): the title's `Sleep(0)` inside a recording task, counted and timed.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod sleep_zero;
// mac (`VICTORY_SLEEP_ZERO_SKIP=1|2`, off by default; from vodka-macos d16acab): that `Sleep(0)`, or it and a second one, returns at once.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod sleep_yield;
// mac (`VICTORY_PAUSE_WATCH=1` with `VICTORY_DSTORAGE_STATS=1`, log only): who wakes the title's thread that sends its reads.
pub mod event_watch;
// mac (`VICTORY_SLEEP_DIRECT=waits`, off by default, log only): the title's waits with a time limit, and how late they end.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod wait_lag;
pub mod speech;
pub mod storage;
pub mod xasync;
pub mod xg;
pub mod xgame;
pub mod xgameruntime;
pub mod xgamesave;
pub mod xgameui;
#[cfg(windows)]
pub mod streamed_final;
#[cfg(windows)]
pub mod xmem;
pub mod xnetworking;
pub mod xpackage;
pub mod xstore;
pub mod xsystem;
pub mod xuser;

use std::sync::{Mutex, MutexGuard};

use crate::HleModule;

/// Locks `mutex`, taking the data even if a thread panicked holding it.
pub(crate) fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn all() -> Vec<HleModule> {
    let mut all = vec![
        kernel::module(),
        xgameruntime::module(),
        gameinput::module(),
        d3d12x::module(),
        audio::module(),
        dsp::module(),
        xg::module(),
    ];
    #[cfg(windows)]
    all.push(apu::module());
    #[cfg(windows)]
    all.push(audio::silent::module());
    #[cfg(windows)]
    all.push(media::module());
    #[cfg(windows)]
    all.push(dstorage::module());
    #[cfg(windows)]
    all.push(files::module());
    #[cfg(windows)]
    all.push(lifecycle::module());
    #[cfg(windows)]
    all.push(net::module());
    all.push(rpcrt4::module());
    #[cfg(windows)]
    all.push(xmem::module());
    #[cfg(windows)]
    all.push(xmem::virtual_free_module());
    #[cfg(windows)]
    all.push(xmem::memory_status_module());
    #[cfg(windows)]
    all.push(xsystem::module());
    #[cfg(windows)]
    if fidelityfx::serving() {
        all.push(fidelityfx::module());
    }
    // `VICTORY_MWAITX_WAKE=1` (with `VICTORY_PATCH_AMD`): the patched fence
    // waits sleep until a fence value is written.
    #[cfg(windows)]
    if victory_loader::amd::wake_mode() {
        victory_gpu::fence::on_moved(victory_loader::amd::fence_moved);
    }
    // mac (`VICTORY_XMEM_STATS=1`, log only): the mappings' line is told
    // which pause of the title's is on by the pause watch, which the GPU
    // side cannot see.
    #[cfg(windows)]
    victory_gpu::map_time::pause_from(victory_loader::pause_watch::kind2_span);
    // mac (`VICTORY_SLEEP_DIRECT=audio|1|log`; from WinMac ab1d7f8): the
    // title's Sleep is this module's only with the switch; without it the
    // import goes to the host as ever.
    #[cfg(windows)]
    if sleep_direct::on() {
        all.push(sleep_direct::module());
    }
    // mac (`VICTORY_SLEEP_DIRECT=waits`; log only): the title's waits with
    // a time limit are counted; without it the imports go to the host.
    #[cfg(windows)]
    if wait_lag::on() {
        all.push(wait_lag::module());
    }
    // mac (`VICTORY_PAUSE_WATCH=1` with `VICTORY_DSTORAGE_STATS=1`; log
    // only): the title's WaitForSingleObject, SetEvent and ReleaseSemaphore
    // pass through the event watch only with both; without them the imports
    // go to the host as ever.
    #[cfg(windows)]
    if event_watch::on() {
        all.push(event_watch::module());
    }
    // `VICTORY_METAL_FRAME_THREAD=1` (log only): those waits by thread.
    #[cfg(windows)]
    victory_gpu::fence::waits_by_thread(victory_loader::amd::thread_waits);
    all
}
