//! [`MultiWorker`] and [`MultiEp`]: `Send + Sync` handles for a worker UCX
//! granted `ThreadMode::Multi`, with no crate lock anywhere.
//!
//! # Why this is not [`MtWorker`](crate::worker::MtWorker)
//!
//! `MtWorker` serializes every call through one mutex, and
//! [`MtWorker::with_worker`](crate::worker::MtWorker::with_worker) holds that
//! mutex for its whole closure, so a flush waited for inside it blocks every
//! other thread's call on the worker until the remote side answers. That is
//! SERIALIZED access, whatever mode UCX granted. `MultiWorker` takes no lock:
//! concurrency control is UCX's own, and every wait here is a loop the
//! calling thread runs itself, so other threads can enter the worker between
//! its iterations.
//!
//! # Soundness
//!
//! `unsafe impl Send + Sync` for both types rests on two facts:
//!
//! 1. **The granted mode is checked at runtime.** [`MultiWorker::new`]
//!    queries the mode UCX actually granted (`ucp_worker_query` with
//!    `UCP_WORKER_ATTR_FIELD_THREAD_MODE`) and refuses anything other than
//!    `UCS_THREAD_MODE_MULTI` with `UCS_ERR_INVALID_PARAM`. The requested
//!    mode is not trusted: a UCX built without `--enable-mt` accepts a
//!    `Multi` request and grants `Single` (UCX 1.20 `ucp_worker.c`,
//!    `ucp_worker_create`: the `UCP_WORKER_FLAG_THREAD_MULTI` bit is set only
//!    `#if ENABLE_MT`), and such a worker is refused here. Under a granted
//!    `MULTI`, UCX documents concurrent calls on the worker and its endpoints
//!    as thread safe: each `ucp_*` worker/endpoint entry point takes the
//!    worker's lock (`UCP_WORKER_THREAD_CS_ENTER_CONDITIONAL`, a recursive
//!    spinlock) and releases it before it returns.
//! 2. **No wait holds a lock.** The only Rust-side state reachable through a
//!    shared [`Worker`] or [`Ep`] is atomics (`Worker::alive`, the debug
//!    progress flag) and immutable fields; `Worker`'s non-atomic state
//!    (`am_handlers`) is behind `&mut self`, which a shared `MultiWorker`
//!    never hands out. [`MultiWorker::flush`], [`MultiWorker::fence`],
//!    [`MultiWorker::wait_request`], [`MultiEp::flush`] and
//!    [`MultiEp::close`] post a non-blocking UCX operation, then loop
//!    `ucp_worker_progress` + a request status check. Each iteration enters
//!    and leaves UCX's lock, and there is no crate lock at all. None of them
//!    calls the blocking `ucp_worker_flush` or `ucp_worker_fence`: in UCX
//!    1.20 both wait while holding the worker lock (`rma/flush.c`,
//!    `ucp_worker_flush` and the strong-mode `ucp_worker_fence`), which would
//!    stop every other thread on this worker for the whole wait.
//!
//! What this does not change: the borrowed request types (`OwningRequest`,
//! `FetchAmoRequest`, ...) stay `!Send + !Sync` and are completed on the
//! thread that posted them, plain [`Ep`] stays `!Send + !Sync`, and
//! [`StWorker`](crate::worker::StWorker) stays `!Send + !Sync`:
//!
//! ```compile_fail
//! fn require_sync<T: Sync>() {}
//! require_sync::<ucx_sys::ep::Ep>();
//! ```
//!
//! ```compile_fail
//! fn require_send<T: Send>() {}
//! require_send::<ucx_sys::ep::Ep>();
//! ```
//!
//! ```compile_fail
//! fn require_sync<T: Sync>() {}
//! require_sync::<ucx_sys::worker::StWorker>();
//! ```
//!
//! ```compile_fail
//! fn require_send<T: Send>() {}
//! require_send::<ucx_sys::worker::StWorker>();
//! ```
//!
//! ```compile_fail
//! fn require_sync<T: Sync>() {}
//! require_sync::<ucx_sys::worker::Worker>();
//! ```
//!
//! The positive side, for contrast:
//!
//! ```
//! fn require_send_sync<T: Send + Sync>() {}
//! require_send_sync::<ucx_sys::worker::MultiWorker>();
//! require_send_sync::<ucx_sys::worker::MultiEp>();
//! ```
//!
//! # Performance note
//!
//! `MULTI` makes concurrent calls safe, not free: UCX's worker lock is a
//! spinlock, so threads that progress one worker in tight loops contend on
//! one cache line (`THREADING.md` §2.1). The wait loops here spin on
//! `progress()` like every other completion loop in this crate.

use crate::ep;
use crate::ep::{CloseMode, Ep};
use crate::ffi::*;
use crate::worker::{Worker, WorkerAttrFields};
use crate::{Completion, Request, RequestParamBuilder, Status};
use std::sync::Arc;

/// A cloneable, `Send + Sync` handle to a worker UCX granted
/// `ThreadMode::Multi`. No crate mutex.
///
/// Clones share one UCX worker. The worker is destroyed (its usual
/// flush-and-destroy `Drop`) when the last clone, including the clones held
/// by [`MultiEp`]s, is dropped, which may happen on any thread. As with every
/// worker, drop the last clone before the UCX [`Context`](crate::context::Context)
/// it was created on.
///
/// See the [module docs](self) for the soundness argument.
///
/// ```no_run
/// # use ucx_sys::{
/// #     context::{Config, Context, Flags, ParamsBuilder as ContextParamsBuilder},
/// #     worker::{MultiWorker, ParamsBuilder},
/// # };
/// # fn demo() -> Result<(), ucx_sys::Status> {
/// let mut context = Context::new(
///     &Config::read("", "").expect("config read"),
///     &ContextParamsBuilder::new().features(Flags::Rma).mt_workers_shared(1).build(),
/// )
/// .expect("context create");
/// let mut params = ParamsBuilder::new();
/// params.thread_mode(ucx_sys::ThreadMode::Multi);
/// // UCS_ERR_INVALID_PARAM unless UCX really granted MULTI (needs a UCX
/// // built with --enable-mt).
/// let multi = MultiWorker::new(context.worker_create(&params.build())?)?;
/// std::thread::scope(|scope| {
///     scope.spawn(|| multi.flush()); // waits, holding no lock
///     scope.spawn(|| multi.progress()); // not blocked by the flush
/// });
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct MultiWorker {
    inner: Arc<MultiWorkerInner>,
}

struct MultiWorkerInner {
    worker: Worker,
}

impl std::fmt::Debug for MultiWorker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MultiWorker")
            .finish_non_exhaustive()
    }
}

// SAFETY: `MultiWorker::new` admits a worker only after `ucp_worker_query`
// reported the GRANTED mode UCS_THREAD_MODE_MULTI (a non-MT UCX build grants
// Single for a Multi request and is refused). Under MULTI, UCX takes and
// releases the worker lock inside every worker/endpoint call, so the worker
// may be used from, and destroyed on, any thread. The Rust state behind the
// shared `Worker` is atomics and immutable fields; its only non-atomic state
// is `am_handlers: Vec<Arc<AmHandler>>` (worker.rs:62), which is appended
// only under `&mut self` (`Worker::am_register_handler`, am.rs:352, and
// `Worker::am_register_handler_sync`, am.rs:390) and never read or mutated
// through a shared `&Worker`, so a shared `MultiWorker` never hands it out.
// No method here holds a lock (ours or UCX's) across a
// wait: every wait is post + `progress()` + status check, so another thread
// can enter between iterations. This is a soundness argument about the
// current API surface: adding a `&self` method that mutates `am_handlers`
// (or any other non-atomic field) would invalidate it.
unsafe impl Send for MultiWorker {}
// SAFETY: see `Send` above. Concurrent `&MultiWorker` calls reach UCX
// concurrently; that is what the checked MULTI grant permits.
unsafe impl Sync for MultiWorker {}

impl MultiWorker {
    /// Wrap a worker only when UCX reports it was granted `ThreadMode::Multi`.
    ///
    /// The requested mode is not trusted: the granted mode is queried
    /// ([`Worker::query`] with [`WorkerAttrFields::THREAD_MODE`], as
    /// [`StWorker::new`](crate::worker::StWorker::new) and
    /// [`MtWorker::new`](crate::worker::MtWorker::new) do), and anything other
    /// than [`crate::ThreadMode::Multi`] is refused with
    /// `UCS_ERR_INVALID_PARAM`. The refused worker is dropped (its usual
    /// flush-and-destroy `Drop`). A UCX library built without `--enable-mt`
    /// grants `Single` for a `Multi` request, so on such a build this always
    /// refuses.
    #[allow(clippy::arc_with_non_send_sync)]
    pub fn new(worker: Worker) -> Result<Self, Status> {
        let mode = worker
            .query(WorkerAttrFields::THREAD_MODE)?
            .thread_mode
            .ok_or(ucs_status_t::UCS_ERR_INVALID_PARAM)?;
        if !matches!(mode, crate::ThreadMode::Multi) {
            return Err(Status(ucs_status_t::UCS_ERR_INVALID_PARAM));
        }
        #[allow(unused_mut)]
        let mut worker = worker;
        #[cfg(debug_assertions)]
        {
            // Concurrent progress is the documented use of a MULTI worker;
            // the debug re-entry panic in `Worker::progress` must not fire.
            worker.concurrent_progress = true;
        }
        Ok(Self {
            inner: Arc::new(MultiWorkerInner { worker }),
        })
    }

    /// Borrow the underlying worker. No lock is taken.
    ///
    /// For non-blocking posts (`Ep::rma_put(worker, ..)` and friends) and
    /// their `progress` + `try_complete` loops on the posting thread. The
    /// same rule as [`Self::with_worker`] applies: do not call
    /// [`Worker::fence`] on it (it can wait while holding UCX's worker lock).
    pub fn worker(&self) -> &Worker {
        &self.inner.worker
    }

    /// Run `operation` against the underlying worker. No lock is taken, so
    /// several threads can be inside `with_worker` on the same worker at
    /// once.
    ///
    /// For non-blocking posts. The closure must not wait: there is no crate
    /// lock to hold, but a blocking UCX call inside it ([`Worker::fence`] in
    /// UCX's default strong fence mode) waits while holding UCX's worker
    /// lock, which stops every other thread on this worker. Use
    /// [`Self::flush`], [`Self::fence`] or [`Self::wait_request`] to wait.
    pub fn with_worker<F, T>(&self, operation: F) -> T
    where
        F: FnOnce(&Worker) -> T,
    {
        operation(&self.inner.worker)
    }

    /// One non-blocking progress round (`ucp_worker_progress`). Safe to call
    /// from several threads at once; UCX serializes them on its worker
    /// spinlock (see the module's performance note).
    pub fn progress(&self) -> bool {
        self.inner.worker.progress()
    }

    /// Complete every operation posted on this worker before the call, at the
    /// origin and the target (`ucp_worker_flush_nbx` semantics).
    ///
    /// Posts a non-blocking worker flush, then loops [`Self::progress`] +
    /// `try_complete` until it is done. Holds no lock across the loop, so
    /// other threads keep using the worker while this one waits. Does not
    /// call the blocking `ucp_worker_flush`, which holds UCX's worker lock for
    /// its whole wait. Returns the flush's error status if it fails.
    pub fn flush(&self) -> Result<(), Status> {
        let worker = &self.inner.worker;
        let flush = worker.flush(&RequestParamBuilder::new().build())?;
        drive(worker, flush)
    }

    /// Order the operations posted on this worker before the call before the
    /// ones posted after it.
    ///
    /// Implemented as [`Self::flush`] (a flush is a fence that also completes
    /// the earlier operations), not as `ucp_worker_fence`. With UCX's default
    /// `UCX_FENCE_MODE=auto` and the protocol layer on, `ucp_worker_fence`
    /// resolves to `strong`, which is itself a full flush, waited for while
    /// UCX holds the worker lock (`rma/flush.c`). This version waits holding
    /// no lock. The cost on a weak-fence configuration is a flush where UCX
    /// would have issued a transport fence. One difference from UCX's strong
    /// fence: that one passes `UCT_FLUSH_FLAG_REMOTE` (global visibility on
    /// IB rc/dc), which the public `ucp_worker_flush_nbx` used here does not.
    /// Operations are still completed at the target before this returns.
    pub fn fence(&self) -> Result<(), Status> {
        self.flush()
    }

    /// Wait for a raw UCX request to finish, then free it.
    ///
    /// Loops [`Self::progress`] + `ucp_request_check_status` holding no lock.
    /// Returns the request's completion status. `request` must belong to this
    /// worker: the loop progresses only this worker, so another worker's
    /// request would never complete here.
    pub fn wait_request(&self, request: Request) -> Result<(), Status> {
        loop {
            match request.check_finished() {
                // `request` drops here (`ucp_request_free`).
                Ok(true) => return Ok(()),
                Ok(false) => {
                    self.progress();
                }
                Err(status) => return Err(status),
            }
        }
    }

    /// Create an endpoint on this worker. The returned [`MultiEp`] keeps this
    /// worker alive (it holds a clone), so the endpoint is always closed
    /// before its worker is destroyed.
    pub fn create_ep(&self, params: ep::Params<'_>) -> Result<MultiEp, Status> {
        let ep = self.inner.worker.create_ep(params)?;
        Ok(MultiEp {
            ep: Some(ep),
            worker: self.clone(),
        })
    }

    /// Pack this worker's address (`ucp_worker_get_address`).
    pub fn pack_address(&self) -> Result<Vec<u8>, Status> {
        self.inner
            .worker
            .pack_address()
            .map(|address| address.to_vec())
    }

    /// Wake a thread blocked in [`Worker::wait`] on this worker
    /// (`ucp_worker_signal`).
    pub fn signal(&self) -> Result<(), Status> {
        self.inner.worker.signal()
    }

    /// The worker's event file descriptor (`ucp_worker_get_efd`).
    pub fn get_efd(&self) -> Result<i32, Status> {
        self.inner.worker.get_efd()
    }

    /// Arm the worker's event file descriptor (`ucp_worker_arm`).
    pub fn arm(&self) -> Result<(), Status> {
        self.inner.worker.arm()
    }
}

/// Drive a data-less owned completion to the end on `worker`: progress +
/// `try_complete`, no lock held.
fn drive(worker: &Worker, completion: ep::OpCompletion<'_>) -> Result<(), Status> {
    let mut request = match completion {
        Completion::Immediate(()) => return Ok(()),
        Completion::Pending(request) => request,
    };
    loop {
        match request.try_complete() {
            Ok(result) => return result.map_err(|failed| failed.status),
            Err(still) => request = still,
        }
        worker.progress();
    }
}

/// A `Send + Sync` endpoint on a [`MultiWorker`].
///
/// Holds a clone of its worker, so the endpoint is closed (by
/// [`Self::close`], or by `Drop`) before the worker is destroyed. Posts go
/// through the plain [`Ep`] API with [`Self::ep`] and [`Self::worker`]; the
/// requests they return borrow the worker and stay on the posting thread.
///
/// ```no_run
/// # use ucx_sys::{rma::RemoteKey, worker::MultiEp, Completion, RequestParamBuilder};
/// # fn demo(mep: &MultiEp, packed_rkey: &[u8], addr: u64) -> Result<(), ucx_sys::Status> {
/// std::thread::scope(|scope| {
///     for _ in 0..2 {
///         scope.spawn(|| {
///             let rkey = RemoteKey::unpack(mep.ep(), packed_rkey)?;
///             let w = mep.worker().worker();
///             let put = mep.ep().rma_put(w, vec![1u8; 8], addr, &rkey,
///                                        &RequestParamBuilder::new().build())?;
///             if let Completion::Pending(mut request) = put {
///                 loop {
///                     w.progress();
///                     match request.try_complete() {
///                         Ok(result) => { result.map_err(|f| f.status)?; break; }
///                         Err(still) => request = still,
///                     }
///                 }
///             }
///             drop(rkey);
///             mep.flush() // endpoint-scoped, holds no lock while it waits
///         });
///     }
/// });
/// # Ok(())
/// # }
/// ```
pub struct MultiEp {
    // Declared before `worker`: the endpoint drops before this clone of its
    // worker. `None` only after `close` took it.
    ep: Option<Ep>,
    worker: MultiWorker,
}

impl std::fmt::Debug for MultiEp {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("MultiEp").finish_non_exhaustive()
    }
}

// SAFETY: the endpoint was created on a worker whose GRANTED mode is
// UCS_THREAD_MODE_MULTI (only `MultiWorker::create_ep` builds this type).
// Every `ucp_ep_*` call on it enters that worker's UCX lock, and the `Ep`'s
// Rust state is a raw handle plus an `Arc<AtomicBool>`. The endpoint is
// closed before its worker is destroyed because this value holds a worker
// clone. `flush`/`close` wait with post + `progress()` + status checks and
// hold no lock across the wait.
unsafe impl Send for MultiEp {}
// SAFETY: see `Send` above.
unsafe impl Sync for MultiEp {}

impl MultiEp {
    fn inner(&self) -> &Ep {
        self.ep
            .as_ref()
            .expect("MultiEp endpoint is present until close consumes it")
    }

    /// The endpoint, for posting through the [`Ep`] API. Pass
    /// [`Self::worker`]`.worker()` as its worker argument.
    pub fn ep(&self) -> &Ep {
        self.inner()
    }

    /// The worker this endpoint belongs to.
    pub fn worker(&self) -> &MultiWorker {
        &self.worker
    }

    /// Complete every operation posted on this endpoint before the call, at
    /// the origin and the target (`ucp_ep_flush_nbx`), holding no lock while
    /// it waits. Operations on the worker's other endpoints are not waited
    /// for.
    pub fn flush(&self) -> Result<(), Status> {
        let worker = self.worker.worker();
        let flush = self
            .inner()
            .flush(worker, &RequestParamBuilder::new().build())?;
        drive(worker, flush)
    }

    /// Close the endpoint and wait for the close to finish, holding no lock
    /// while it waits (`ucp_ep_close_nbx` + progress loop).
    ///
    /// `CloseMode::Flush` waits for the endpoint's outstanding operations,
    /// which needs the peer to make progress. `CloseMode::Force` completes
    /// at once, but UCX accepts it only for endpoints created with
    /// `ErrorHandlerMode::Peer`; otherwise the endpoint is handed back in
    /// [`MultiCloseError::ep`].
    pub fn close(mut self, mode: CloseMode) -> Result<(), MultiCloseError> {
        let ep = self.ep.take().expect("MultiEp endpoint is present");
        let worker = self.worker.clone();
        let result = match ep.close(worker.worker(), mode) {
            Ok(completion) => drive(worker.worker(), completion)
                .map_err(|status| MultiCloseError { status, ep: None }),
            Err(error) => Err(MultiCloseError {
                status: error.status,
                ep: error.ep.map(|ep| MultiEp {
                    ep: Some(ep),
                    worker: worker.clone(),
                }),
            }),
        };
        result
    }
}

/// Error from [`MultiEp::close`].
#[derive(Debug)]
pub struct MultiCloseError {
    /// Why the close failed.
    pub status: Status,
    /// The endpoint, when UCX did not consume it (`CloseMode::Force` refused
    /// for lack of peer error handling). `None` when it was consumed.
    pub ep: Option<MultiEp>,
}

impl std::fmt::Display for MultiCloseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "endpoint close failed: {}", self.status)
    }
}

impl std::error::Error for MultiCloseError {}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins the manual `unsafe impl Send + Sync` bounds. This does not
    /// establish soundness — the SAFETY block above does — it only fails if
    /// the impl or the bounds are removed/changed.
    #[test]
    fn multi_worker_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<MultiWorker>();
        assert_send_sync::<MultiEp>();
    }

    use crate::context::{Config, Context, Flags, ParamsBuilder as ContextParamsBuilder};
    use crate::memh::MemHandle;
    use crate::rma::RemoteKey;
    use crate::worker::{MtWorker, ParamsBuilder, RemoteWorkerAddress};
    use crate::{ErrorHandlerMode, ThreadMode};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// Set to `1` (the CI job built against an `--enable-mt` UCX does) to make
    /// the tests that need a granted MULTI fail instead of skipping when UCX
    /// does not grant it. Not named `UCX_*`: UCX warns about unknown `UCX_*`
    /// variables.
    const REQUIRE_MT: &str = "UCXRS_REQUIRE_MT";

    fn context(tls: Option<&std::ffi::CStr>) -> Context {
        let config = Config::read("", "").expect("config read");
        if let Some(tls) = tls {
            // SAFETY: live config handle; NUL-terminated name and value.
            let status = unsafe { ucp_config_modify(config.handle, c"TLS".as_ptr(), tls.as_ptr()) };
            assert_eq!(status, ucs_status_t::UCS_OK, "pin TLS={tls:?}");
        }
        let params = ContextParamsBuilder::new()
            .features(Flags::Rma | Flags::Am)
            .mt_workers_shared(1)
            .build();
        Context::new(&config, &params).expect("context create")
    }

    fn worker(context: &mut Context, mode: ThreadMode) -> Worker {
        let mut params = ParamsBuilder::new();
        params.thread_mode(mode);
        context
            .worker_create(&params.build())
            .expect("worker create")
    }

    fn granted(worker: &Worker) -> ThreadMode {
        worker
            .query(WorkerAttrFields::THREAD_MODE)
            .expect("query")
            .thread_mode
            .expect("thread mode present")
    }

    /// A `MultiWorker`, or `None` (test skipped) when this UCX library does not
    /// grant MULTI (built without `--enable-mt`). With `UCXRS_REQUIRE_MT=1` a
    /// missing grant fails the test instead.
    fn multi_or_skip(context: &mut Context, test: &str) -> Option<MultiWorker> {
        let worker = worker(context, ThreadMode::Multi);
        let mode = granted(&worker);
        if mode != ThreadMode::Multi {
            assert_ne!(
                std::env::var(REQUIRE_MT).as_deref(),
                Ok("1"),
                "{test}: {REQUIRE_MT}=1 but UCX granted {mode:?} for a Multi request \
                 (is LD_LIBRARY_PATH/UCX_PREFIX an --enable-mt UCX?)"
            );
            eprintln!(
                "skipping {test}: UCX granted {mode:?} for a Multi request (UCX built \
                 without --enable-mt); set {REQUIRE_MT}=1 to make this a failure"
            );
            return None;
        }
        Some(MultiWorker::new(worker).expect("UCX granted Multi"))
    }

    /// Spin until `done()` or `limit` elapses.
    fn wait_for(limit: Duration, done: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        while !done() {
            if start.elapsed() > limit {
                return false;
            }
            std::thread::yield_now();
        }
        true
    }

    #[test]
    fn new_refuses_a_single_worker() {
        let mut context = context(None);
        let worker = worker(&mut context, ThreadMode::Single);
        assert_eq!(granted(&worker), ThreadMode::Single);
        assert!(matches!(
            MultiWorker::new(worker),
            Err(Status(ucs_status_t::UCS_ERR_INVALID_PARAM))
        ));
    }

    #[test]
    fn new_refuses_a_serialized_worker() {
        let mut context = context(None);
        let worker = worker(&mut context, ThreadMode::Serialized);
        assert_eq!(granted(&worker), ThreadMode::Serialized);
        assert!(matches!(
            MultiWorker::new(worker),
            Err(Status(ucs_status_t::UCS_ERR_INVALID_PARAM))
        ));
    }

    /// The check is on the GRANTED mode. A UCX built without `--enable-mt`
    /// grants Single for a Multi request, and `new` must refuse that worker;
    /// an MT build grants Multi and `new` accepts it. Runs on both.
    #[test]
    fn new_follows_the_granted_mode_not_the_requested_one() {
        let mut context = context(None);
        let worker = worker(&mut context, ThreadMode::Multi);
        match granted(&worker) {
            ThreadMode::Multi => {
                let multi = MultiWorker::new(worker).expect("UCX granted Multi");
                let _ = multi.progress();
            }
            other => {
                assert_eq!(other, ThreadMode::Single, "non-MT UCX grants Single");
                assert!(matches!(
                    MultiWorker::new(worker),
                    Err(Status(ucs_status_t::UCS_ERR_INVALID_PARAM))
                ));
            }
        }
    }

    #[test]
    fn idle_multi_worker_flush_fence_and_wait_request_return() {
        let mut context = context(None);
        let Some(multi) = multi_or_skip(&mut context, "idle_multi_worker") else {
            return;
        };
        multi.flush().expect("flush");
        multi.fence().expect("fence");
        // A raw request: a worker flush posted through the raw FFI.
        let params = RequestParamBuilder::new().build();
        // SAFETY: live worker; the request carries no buffer.
        let raw = unsafe { ucp_worker_flush_nbx(multi.worker().handle, &params.handle) };
        match crate::status_ptr_to_result(raw).expect("post flush") {
            crate::Pending::InProgress(request) => multi.wait_request(request).expect("wait"),
            crate::Pending::Complete => {}
        }
        let clone = multi.clone();
        std::thread::spawn(move || {
            let _ = clone.progress();
            clone.flush().expect("flush on another thread");
        })
        .join()
        .expect("thread");
    }

    /// The acceptance test for #236. Thread A posts a put to a peer worker that
    /// is not progressing (tcp: the put and the endpoint's wireup both need
    /// the peer to answer) and blocks in `MultiWorker::flush`. While A is
    /// blocked, thread B calls `progress()` on the same worker, then posts and
    /// completes a put through a loopback endpoint on the same worker, flushes
    /// that endpoint, closes it, and returns. Only then does the test let the
    /// peer progress, and A's flush completes.
    ///
    /// A crate lock held across the flush wait, or the blocking
    /// `ucp_worker_flush` (which holds UCX's worker lock for the whole wait),
    /// leaves B stuck until the peer is progressed; the test reports that as
    /// a failure instead of hanging.
    #[test]
    fn flush_waiting_on_a_silent_peer_does_not_block_other_threads() {
        const PAYLOAD: &[u8; 8] = b"to-peer!";
        const LOOPBACK: &[u8; 8] = b"loopback";
        let mut context = context(Some(c"tcp"));
        let Some(multi) = multi_or_skip(&mut context, "flush_waiting_on_a_silent_peer") else {
            return;
        };
        // The silent peer: a Single worker owned by this thread, progressed
        // only when the test says so.
        let peer = worker(&mut context, ThreadMode::Single);
        let peer_address =
            RemoteWorkerAddress::new(peer.pack_address().expect("peer address").to_vec());
        let to_peer = multi
            .create_ep(
                ep::ParamsBuilder::new()
                    .address(&peer_address)
                    .err_mode(ErrorHandlerMode::Peer)
                    .build(),
            )
            .expect("endpoint to peer");

        let mut target = [0u8; 8];
        let target_addr = target.as_mut_ptr() as u64;
        let target_memh = MemHandle::map_slice(&context, &mut target, 0).expect("map target");
        let target_rkey =
            RemoteKey::pack(&context, target_memh.mem_handle()).expect("pack target rkey");

        let in_flush = AtomicBool::new(false);
        let flushed = AtomicBool::new(false);
        let (b_done, b_result) = mpsc::channel::<Result<bool, String>>();
        let mut b_outcome = None;
        let mut a_outcome = None;
        let mut peer_rounds = 0usize;

        std::thread::scope(|scope| {
            // Thread A: post to the silent peer, then block in flush.
            let a = scope.spawn(|| {
                let w = multi.worker();
                let rkey = RemoteKey::unpack(to_peer.ep(), &target_rkey).expect("unpack rkey");
                let put = to_peer
                    .ep()
                    .rma_put(
                        w,
                        PAYLOAD.to_vec(),
                        target_addr,
                        &rkey,
                        &RequestParamBuilder::new().build(),
                    )
                    .expect("post put to peer");
                in_flush.store(true, Ordering::SeqCst);
                let result = multi.flush();
                flushed.store(true, Ordering::SeqCst);
                if let Completion::Pending(mut request) = put {
                    loop {
                        match request.try_complete() {
                            Ok(done) => {
                                done.expect("put to peer");
                                break;
                            }
                            Err(still) => request = still,
                        }
                        w.progress();
                    }
                }
                drop(rkey);
                result
            });

            // Thread B: progress + a full post/complete round on the same
            // worker while A is blocked in flush.
            let context = &context;
            let multi_b = &multi;
            let in_flush = &in_flush;
            let flushed = &flushed;
            scope.spawn(move || {
                let outcome = (|| -> Result<bool, String> {
                    if !wait_for(Duration::from_secs(30), || in_flush.load(Ordering::SeqCst)) {
                        return Err("thread A never reached flush".into());
                    }
                    // Give A time to post the flush and start spinning.
                    std::thread::sleep(Duration::from_millis(200));
                    if flushed.load(Ordering::SeqCst) {
                        return Err("flush completed while the peer was not progressing: \
                                    the test is not discriminating on this transport"
                            .into());
                    }
                    multi_b.progress();
                    let own = RemoteWorkerAddress::new(
                        multi_b
                            .pack_address()
                            .map_err(|s| format!("own address: {s}"))?,
                    );
                    let loopback = multi_b
                        .create_ep(
                            ep::ParamsBuilder::new()
                                .address(&own)
                                .err_mode(ErrorHandlerMode::Peer)
                                .build(),
                        )
                        .map_err(|s| format!("loopback endpoint: {s}"))?;
                    let mut local = [0u8; 8];
                    let local_addr = local.as_mut_ptr() as u64;
                    let memh = MemHandle::map_slice(context, &mut local, 0)
                        .map_err(|s| format!("map local: {s}"))?;
                    let packed = RemoteKey::pack(context, memh.mem_handle())
                        .map_err(|s| format!("pack local rkey: {s}"))?;
                    let rkey = RemoteKey::unpack(loopback.ep(), &packed)
                        .map_err(|s| format!("unpack local rkey: {s}"))?;
                    let w = multi_b.worker();
                    let put = loopback
                        .ep()
                        .rma_put(
                            w,
                            LOOPBACK.to_vec(),
                            local_addr,
                            &rkey,
                            &RequestParamBuilder::new().build(),
                        )
                        .map_err(|s| format!("post loopback put: {s}"))?;
                    if let Completion::Pending(mut request) = put {
                        loop {
                            match request.try_complete() {
                                Ok(done) => {
                                    done.map_err(|f| format!("loopback put: {f}"))?;
                                    break;
                                }
                                Err(still) => request = still,
                            }
                            multi_b.progress();
                        }
                    }
                    loopback
                        .flush()
                        .map_err(|s| format!("loopback flush: {s}"))?;
                    drop(rkey);
                    loopback
                        .close(CloseMode::Force)
                        .map_err(|e| format!("loopback close: {e}"))?;
                    drop(memh);
                    if &local != LOOPBACK {
                        return Err(format!("loopback put landed {local:?}"));
                    }
                    // Still true means A was blocked in flush the whole time.
                    Ok(!flushed.load(Ordering::SeqCst))
                })();
                let _ = b_done.send(outcome);
            });

            // Main thread (the peer's owner): do NOT progress the peer until
            // B has returned or timed out.
            b_outcome = Some(b_result.recv_timeout(Duration::from_secs(30)));
            // Now let the peer answer so A's flush can finish (and, if B was
            // stuck behind a lock, B with it).
            let start = Instant::now();
            let mut warned = false;
            while !a.is_finished() {
                peer.progress();
                peer_rounds += 1;
                if !warned && start.elapsed() > Duration::from_secs(60) {
                    eprintln!("flush still pending after 60 s of peer progress");
                    warned = true;
                }
            }
            a_outcome = Some(a.join().expect("thread A"));
        });

        let b = b_outcome.expect("B outcome recorded");
        match b {
            Ok(Ok(a_was_blocked)) => assert!(
                a_was_blocked,
                "A's flush completed before B returned, without peer progress"
            ),
            Ok(Err(message)) => panic!("thread B: {message}"),
            Err(_) => panic!(
                "thread B did not return within 30 s while A was blocked in flush: \
                 the flush wait blocks other threads on the worker"
            ),
        }
        a_outcome
            .expect("A outcome recorded")
            .expect("A's flush succeeds once the peer progresses");
        assert!(peer_rounds > 0);
        drop(target_memh);
        assert_eq!(&target, PAYLOAD, "put to the peer landed after the flush");

        match to_peer.close(CloseMode::Force) {
            Ok(()) => {}
            Err(error) => panic!("close endpoint to peer: {error}"),
        }
        drop(multi);
        drop(peer);
        drop(context);
    }

    /// Contrast (acceptance criterion): `MtWorker::with_worker` still holds
    /// its mutex for the whole closure, so another thread's `progress()` waits
    /// for it. Runs on any UCX build (Serialized is granted without MT).
    #[test]
    fn mtworker_with_worker_still_holds_its_mutex() {
        let mut context = context(None);
        let mt = MtWorker::new(worker(&mut context, ThreadMode::Serialized)).expect("MtWorker");
        let entered = AtomicBool::new(false);
        let released = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                mt.with_worker(|_| {
                    entered.store(true, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(300));
                    released.store(true, Ordering::SeqCst);
                });
            });
            scope.spawn(|| {
                assert!(wait_for(Duration::from_secs(30), || entered.load(Ordering::SeqCst)));
                let _ = mt.progress();
                assert!(
                    released.load(Ordering::SeqCst),
                    "MtWorker::progress ran while with_worker's closure held the worker"
                );
            });
        });
    }
}
