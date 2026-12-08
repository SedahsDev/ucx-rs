use crate::context::Context;
use crate::ep;
use crate::ep::Ep;
use crate::ffi::*;
use crate::status_ptr_to_result;
use crate::status_to_result;
use crate::worker::address::*;
use crate::worker::params::*;
use crate::Pending;
use crate::Request;
use crate::RequestParam;
use crate::RequestParamBuilder;
use crate::Status;
use bitflags::bitflags;
use std::ffi::CString;
use std::ptr::NonNull;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

#[cfg(debug_assertions)]
struct ProgressGuard<'a> {
    progressing: &'a AtomicBool,
}

#[cfg(debug_assertions)]
impl<'a> ProgressGuard<'a> {
    fn new(progressing: &'a AtomicBool) -> Self {
        if progressing
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            panic!("concurrent progress() on the same worker");
        }
        Self { progressing }
    }
}

#[cfg(debug_assertions)]
impl Drop for ProgressGuard<'_> {
    fn drop(&mut self) {
        self.progressing
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

/// UCX worker ownership wrapper.
///
/// This type is intentionally not `Clone`: a worker handle has one owner and
/// is destroyed on drop.
#[derive(Debug)]
pub struct Worker {
    pub(crate) handle: ucp_worker_h,
    /// The context this worker was created on. Lets operations check that a
    /// buffer's memory handle belongs to the same context (#210).
    pub(crate) context: ucp_context_h,
    pub(crate) alive: Arc<AtomicBool>,
    pub(crate) am_handlers: Vec<std::sync::Arc<crate::am::AmHandler>>,
    #[cfg(debug_assertions)]
    pub(crate) progressing: AtomicBool,
    /// Set by [`MultiWorker::new`](crate::worker::MultiWorker::new) once UCX
    /// granted `ThreadMode::Multi`: concurrent `progress()` is then UCX's
    /// documented use, so the debug re-entry panic is skipped. Never set on
    /// a worker any other wrapper owns.
    #[cfg(debug_assertions)]
    pub(crate) concurrent_progress: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{Config, Context, Flags, ParamsBuilder as ContextParamsBuilder};

    fn setup_worker() -> (Context, Worker) {
        let context_params = ContextParamsBuilder::new()
            .features(Flags::Tag)
            .mt_workers_shared(1)
            .build();
        let mut context =
            Context::new(&Config::read("", "").expect("config read"), &context_params)
                .expect("context create");
        let mut worker_params = ParamsBuilder::new();
        worker_params.thread_mode(crate::ThreadMode::Serialized);
        let worker_params = worker_params.build();
        let worker = context
            .worker_create(&worker_params)
            .expect("worker create");
        (context, worker)
    }

    #[test]
    fn progress_works_with_a_real_worker() {
        let (_context, worker) = setup_worker();
        let _ = worker.progress();
    }

    #[test]
    fn single_mode_worker_cannot_be_wrapped() {
        let context_params = ContextParamsBuilder::new()
            .features(Flags::Tag)
            .mt_workers_shared(1)
            .build();
        let mut context =
            Context::new(&Config::read("", "").expect("config read"), &context_params)
                .expect("context create");
        let mut params = ParamsBuilder::new();
        params.thread_mode(crate::ThreadMode::Single);
        let worker = context
            .worker_create(&params.build())
            .expect("worker create");
        assert!(matches!(
            MtWorker::new(worker),
            Err(Status(ucs_status_t::UCS_ERR_INVALID_PARAM))
        ));
    }

    fn setup_single_worker() -> (Context, Worker) {
        let context_params = ContextParamsBuilder::new()
            .features(Flags::Tag)
            .mt_workers_shared(1)
            .build();
        let mut context =
            Context::new(&Config::read("", "").expect("config read"), &context_params)
                .expect("context create");
        let mut worker_params = ParamsBuilder::new();
        worker_params.thread_mode(crate::ThreadMode::Single);
        let worker_params = worker_params.build();
        let worker = context
            .worker_create(&worker_params)
            .expect("worker create");
        (context, worker)
    }

    #[test]
    fn single_mode_worker_wraps_in_stworker() {
        let (_context, worker) = setup_single_worker();
        // UCX granted Single for this worker, so StWorker accepts it — the
        // same worker was refused by MtWorker above.
        let granted = worker
            .query(WorkerAttrFields::THREAD_MODE)
            .expect("query")
            .thread_mode
            .expect("thread mode present");
        assert_eq!(granted, crate::ThreadMode::Single);
        let st = StWorker::new(worker).expect("UCX granted Single");
        // Clones share the same underlying worker (no worker is duplicated).
        let _clone = st.clone();
    }

    #[test]
    fn serialized_mode_worker_is_refused_by_stworker() {
        let (_context, worker) = setup_worker();
        assert!(matches!(
            StWorker::new(worker),
            Err(Status(ucs_status_t::UCS_ERR_INVALID_PARAM))
        ));
    }

    #[test]
    fn stworker_progresses_the_underlying_worker() {
        let (_context, worker) = setup_single_worker();
        let st = StWorker::new(worker).expect("UCX granted Single");
        // Both accessors reach the same worker without any lock.
        let _ = st.progress();
        st.with(|w| {
            let _ = w.progress();
        });
        let _ = st.worker().progress();
    }

    #[test]
    fn serialized_mode_worker_can_progress_through_wrapper() {
        let (_context, worker) = setup_worker();
        let worker = MtWorker::new(worker).expect("UCX should grant a threaded worker");
        let _ = worker.progress();
        let _clone = worker.clone();
    }
}

/// A cloneable, thread-safe handle to a worker configured for serialized or
/// multi-threaded access.
///
/// Construction queries the mode UCX actually granted. Every operation takes
/// the internal mutex for its duration. Cloning this value clones the handle,
/// not the underlying UCX worker; all clones access the same worker.
///
/// Endpoints returned by [`MtWorker::create_ep`] remain `!Send` and `!Sync`.
/// Keep them on the constructing thread, or serialize their use yourself.
/// Owned-data requests (`OwningRequest`, `FetchAmoRequest`, ...) borrow a
/// plain `&Worker`, so they are created and completed inside
/// [`MtWorker::with_worker`] on one thread. Per-operation locking may
/// also negate the parallelism benefit of `ThreadMode::Multi` and should
/// be measured before relying on it for performance.
pub struct MtWorker {
    inner: Arc<MtWorkerInner>,
}

struct MtWorkerInner {
    worker: std::sync::Mutex<Worker>,
}

impl Clone for MtWorker {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl std::fmt::Debug for MtWorker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("MtWorker").finish_non_exhaustive()
    }
}

// SAFETY: `new` admits only workers whose UCX-granted mode is SERIALIZED or
// MULTI, and every operation below locks the worker mutex before accessing it.
unsafe impl Send for MtWorker {}
// SAFETY: See the `Send` implementation. Shared handles cannot access the
// contained worker without taking the same mutex. However, `create_ep` returns
// an `Ep` that remains `!Send` and `!Sync`, so this mutex does not make endpoints
// derived from the `MtWorker` thread-safe; callers must serialize their use.
unsafe impl Sync for MtWorker {}

impl MtWorker {
    /// Wrap a worker only when UCX reports a thread-safe worker mode.
    #[allow(clippy::arc_with_non_send_sync)]
    pub fn new(worker: Worker) -> Result<Self, Status> {
        let mode = worker
            .query(WorkerAttrFields::THREAD_MODE)?
            .thread_mode
            .ok_or(ucs_status_t::UCS_ERR_INVALID_PARAM)?;
        if !matches!(
            mode,
            crate::ThreadMode::Serialized | crate::ThreadMode::Multi
        ) {
            return Err(Status(ucs_status_t::UCS_ERR_INVALID_PARAM));
        }
        Ok(Self {
            inner: Arc::new(MtWorkerInner {
                worker: std::sync::Mutex::new(worker),
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Worker> {
        self.inner
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Run `operation` against the underlying worker while holding the
    /// serialization lock.
    ///
    /// This is the escape hatch for entry points that take a `&Worker` directly,
    /// such as the owned-data operations (`Ep::rma_put`, `Ep::amo_fadd32`, and
    /// friends), whose requests borrow the worker. The lock is
    /// held for the whole call.
    ///
    /// `operation` must not re-enter this `MtWorker` (for example by calling
    /// [`MtWorker::progress`]): the internal mutex
    /// is not reentrant and the call will deadlock.
    ///
    /// Owned completions borrow the `&Worker` passed in, so they cannot leave
    /// the closure: post, progress (`w.progress()`) and `try_complete` inside
    /// it. For example, a worker flush:
    ///
    /// ```no_run
    /// # use ucx_sys::{worker::MtWorker, Completion, RequestParamBuilder};
    /// # fn demo(mt: &MtWorker) -> Result<(), ucx_sys::Status> {
    /// mt.with_worker(|w| {
    ///     let flush = w.flush(&RequestParamBuilder::new().build())?;
    ///     if let Completion::Pending(mut request) = flush {
    ///         loop {
    ///             w.progress(); // not mt.progress(): that would deadlock
    ///             match request.try_complete() {
    ///                 Ok(result) => return result.map_err(|failed| failed.status),
    ///                 Err(still) => request = still,
    ///             }
    ///         }
    ///     }
    ///     Ok(())
    /// })
    /// # }
    /// ```
    pub fn with_worker<F, T>(&self, operation: F) -> T
    where
        F: FnOnce(&Worker) -> T,
    {
        operation(&self.lock())
    }

    pub fn progress(&self) -> bool {
        self.lock().progress()
    }

    /// Apply worker-wide UCX ordering to operations issued before this call.
    pub fn fence(&self) -> Result<(), Status> {
        self.lock().fence()
    }

    pub fn wait(&self) -> Result<(), Status> {
        self.lock().wait()
    }
    pub fn arm(&self) -> Result<(), Status> {
        self.lock().arm()
    }
    pub fn signal(&self) -> Result<(), Status> {
        self.lock().signal()
    }
    pub fn get_efd(&self) -> Result<i32, Status> {
        self.lock().get_efd()
    }
    pub fn create_ep(&self, ep_params: ep::Params<'_>) -> Result<Ep, Status> {
        self.lock().create_ep(ep_params)
    }

    pub fn pack_address(&self) -> Result<Vec<u8>, Status> {
        self.lock().pack_address().map(|address| address.to_vec())
    }
}

/// A cloneable handle to a worker UCX granted `ThreadMode::Single`.
///
/// This is the single-thread counterpart of [`MtWorker`]: it holds the
/// [`Worker`] directly, with **no mutex and no locking anywhere**.
/// Construction queries the mode UCX actually granted and accepts only
/// [`crate::ThreadMode::Single`]; every other mode is refused
/// (`UCS_ERR_INVALID_PARAM`), mirroring how [`MtWorker::new`] refuses
/// Single-mode workers. Cloning this value clones the handle, not the
/// underlying UCX worker; all clones access the same worker.
///
/// # Master-thread-only (`!Send + !Sync`)
///
/// `StWorker` is **not** `Send` and **not** `Sync` — deliberately. UCX
/// grants `Single` mode for single-threaded, **master-thread-only** use:
/// the worker is valid only on the thread that created it, and it has no
/// internal locking of any kind. A safe `Send` would let a clone be
/// *used* on another thread, and a safe `Sync` (plus [`Clone`]) would
/// let two threads race the same worker through entirely safe method
/// calls — `Send`/`Sync` are promises this type cannot keep, so it does
/// not make them. Every clone must be created, used, and dropped on
/// the worker's creating thread, and the **last** clone must be dropped
/// before the UCX context is cleaned up (its `Drop` runs the worker's
/// flush-and-destroy, which Single mode requires on the master thread).
/// If you need to touch the worker from more than one thread, use
/// [`MtWorker`] with a `Serialized`/`Multi` worker instead.
///
/// Endpoints returned by [`StWorker::create_ep`] remain `!Send` and
/// `!Sync`, exactly as with [`MtWorker::create_ep`]. Owned-data
/// requests (`OwningRequest`, `FetchAmoRequest`, ...) borrow a plain
/// `&Worker`, so they are created and completed inside [`StWorker::with`]
/// — on the worker's creating thread, exactly like the closure body
/// itself: no other thread can even hold this handle, so nothing can
/// race them.
///
/// # Example
///
/// ```no_run
/// # use ucx_sys::{
/// #     context::{Config, Context, Flags, ParamsBuilder as ContextParamsBuilder},
/// #     worker::{ParamsBuilder, StWorker},
/// # };
/// # fn demo() -> Result<(), ucx_sys::Status> {
/// let context_params = ContextParamsBuilder::new()
///     .features(Flags::Tag)
///     .mt_workers_shared(1)
///     .build();
/// let mut context =
///     Context::new(&Config::read("", "").expect("config read"), &context_params)
///         .expect("context create");
/// let mut worker_params = ParamsBuilder::new();
/// worker_params.thread_mode(ucx_sys::ThreadMode::Single);
/// let worker = context.worker_create(&worker_params.build())?;
/// let st = StWorker::new(worker)?; // refuses non-Single workers
/// st.with(|w| w.progress()); // no lock, just a reference
/// # Ok(())
/// # }
/// ```
pub struct StWorker {
    inner: Arc<StWorkerInner>,
}

struct StWorkerInner {
    worker: Worker,
}

impl Clone for StWorker {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl std::fmt::Debug for StWorker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("StWorker").finish_non_exhaustive()
    }
}

// Deliberately NOT `unsafe impl Send/Sync`: UCX grants Single mode for
// single-threaded, MASTER-THREAD-ONLY use — the worker is only valid on the
// thread that created it, and it has no internal locking whatsoever. Safe
// `Send` would let a clone be USED on another thread (undefined behavior
// reachable through safe code), and safe `Sync` plus `Clone` lets two
// threads hold handles and race the same worker through entirely safe
// method calls. A "caller must serialize" contract cannot be expressed by
// these impls, because `Send`/`Sync` are PROMISES this type cannot keep.
// StWorker is therefore `!Send + !Sync`, the honest inverse of MtWorker's
// lock-justified impls. The single-thread contract lives with the CONSUMER
// (e.g. openshmem-rs's SHMEM_THREAD_SINGLE surface), which must make its
// own audited assertion at its own boundary.
//
// Lifetime rule (also documented on `StWorker::new`): the LAST `StWorker`
// clone must be dropped on the worker's creating thread, BEFORE the UCX
// context is cleaned up — `StWorkerInner`'s `Drop` runs `Worker`'s usual
// flush-and-destroy, and under Single mode UCX requires that teardown on
// the master thread.

impl StWorker {
    /// Wrap a worker only when UCX reports it runs in `ThreadMode::Single`.
    ///
    /// The requested mode is not trusted: the worker's *granted* mode is
    /// queried (the same [`Worker::query`] with
    /// [`WorkerAttrFields::THREAD_MODE`] that [`MtWorker::new`] uses), and
    /// anything other than [`crate::ThreadMode::Single`] is refused with
    /// `UCS_ERR_INVALID_PARAM` (the worker is then dropped, running its
    /// usual flush-and-destroy `Drop`).
    ///
    /// Single-mode workers are MASTER-THREAD-ONLY: this handle (and every
    /// clone) must be created, used, and dropped on the worker's creating
    /// thread, and the last clone must be dropped before the UCX context
    /// is cleaned up.
    #[allow(clippy::arc_with_non_send_sync)]
    pub fn new(worker: Worker) -> Result<Self, Status> {
        let mode = worker
            .query(WorkerAttrFields::THREAD_MODE)?
            .thread_mode
            .ok_or(ucs_status_t::UCS_ERR_INVALID_PARAM)?;
        if !matches!(mode, crate::ThreadMode::Single) {
            return Err(Status(ucs_status_t::UCS_ERR_INVALID_PARAM));
        }
        Ok(Self {
            inner: Arc::new(StWorkerInner { worker }),
        })
    }

    /// Run `operation` against the underlying worker — **no lock**.
    ///
    /// Unlike [`MtWorker::with_worker`] this takes no mutex; it hands out a
    /// plain `&Worker` reference. That is sound because the type is
    /// master-thread-only: the handle cannot even reach another thread
    /// through safe code (`!Send + !Sync`), so every `with` call runs on
    /// the worker's creating thread. Inside the closure post, own,
    /// progress and complete borrowed requests (`w.progress()` is fine —
    /// no other thread can be racing).
    ///
    /// Because there is no lock to re-enter, a callback re-entry deadlock of
    /// the `MtWorker::with_worker` kind cannot happen here; instead, calling
    /// `with` from a UCX callback still runs on the same worker the callback
    /// is progressing, so the ordinary callback rules
    /// (see the crate-level threading docs) apply unchanged.
    pub fn with<F, T>(&self, operation: F) -> T
    where
        F: FnOnce(&Worker) -> T,
    {
        operation(&self.inner.worker)
    }

    /// Borrow the underlying worker directly, with no lock.
    ///
    /// The same single-thread contract as [`StWorker::with`] applies to every
    /// method call on the returned reference.
    pub fn worker(&self) -> &Worker {
        &self.inner.worker
    }

    pub fn progress(&self) -> bool {
        self.inner.worker.progress()
    }

    /// Apply worker-wide UCX ordering to operations issued before this call.
    pub fn fence(&self) -> Result<(), Status> {
        self.inner.worker.fence()
    }

    pub fn wait(&self) -> Result<(), Status> {
        self.inner.worker.wait()
    }
    pub fn arm(&self) -> Result<(), Status> {
        self.inner.worker.arm()
    }
    pub fn signal(&self) -> Result<(), Status> {
        self.inner.worker.signal()
    }
    pub fn get_efd(&self) -> Result<i32, Status> {
        self.inner.worker.get_efd()
    }
    pub fn create_ep(&self, ep_params: ep::Params<'_>) -> Result<Ep, Status> {
        self.inner.worker.create_ep(ep_params)
    }

    pub fn pack_address(&self) -> Result<Vec<u8>, Status> {
        self.inner
            .worker
            .pack_address()
            .map(|address| address.to_vec())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.alive
            .store(false, std::sync::atomic::Ordering::Release);
        let params = RequestParamBuilder::new().build();
        // Drop is best-effort: never panic during drop glue, and do not wait
        // indefinitely for a UCX request which cannot make progress.
        // Raw flush: the public `flush` returns an owned request whose `Drop`
        // would cancel first; here the flush must run to completion.
        // SAFETY: the worker is still live (destroyed below).
        match status_ptr_to_result(unsafe { ucp_worker_flush_nbx(self.handle, &params.handle) }) {
            Ok(Pending::InProgress(request)) => {
                const MAX_FLUSH_PROGRESS_ROUNDS: usize = 1_000_000;
                for _ in 0..MAX_FLUSH_PROGRESS_ROUNDS {
                    match request.check_finished() {
                        Ok(true) | Err(_) => break,
                        Ok(false) => {
                            self.progress();
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(error) => eprintln!("ucx-sys: worker flush during Drop failed: {error:?}"),
        }
        // `ucp_worker_destroy` releases every active-message handler registered on this
        // worker, so no explicit unregistration is needed here. The Rust closures retained in
        // `am_handlers` are dropped after this function returns (fields drop after `drop`),
        // i.e. only once UCX can no longer invoke them.
        unsafe { ucp_worker_destroy(self.handle) };
    }
}

impl Worker {
    pub(crate) fn new(context: &mut Context, params: &Params) -> Result<Worker, Status> {
        let mut worker: ucp_worker_h = std::ptr::null_mut();

        let result = status_to_result(unsafe {
            ucp_worker_create(context.handle, &params.handle, &mut worker)
        });
        match result {
            Ok(()) => Ok(Worker {
                handle: worker,
                context: context.handle,
                alive: Arc::new(AtomicBool::new(true)),
                am_handlers: Vec::new(),
                #[cfg(debug_assertions)]
                progressing: AtomicBool::new(false),
                #[cfg(debug_assertions)]
                concurrent_progress: false,
            }),
            Err(ucs_status_t) => Err(ucs_status_t),
        }
    }

    pub fn pack_address(&self) -> Result<WorkerAddress<'_>, Status> {
        let mut address: *mut ucp_address_t = std::ptr::null_mut();
        let mut size: usize = 0;

        let result = status_to_result(unsafe {
            ucp_worker_get_address(self.handle, &mut address, &mut size)
        });
        match result {
            Ok(()) => Ok(WorkerAddress {
                handle: address,
                parent: self,
                size,
            }),
            Err(ucs_status_t) => Err(ucs_status_t),
        }
    }

    #[inline]
    /// Make one non-blocking progress attempt on this worker.
    ///
    /// In a UCX build with multi-thread support, concurrent calls are
    /// safe when this worker uses `ThreadMode::Multi`, but they contend on
    /// UCX's internal pthread spinlock. Losing callers busy-wait and perform
    /// atomic read-modify-writes on the shared lock word, causing cache-line
    /// thrashing. In a non-MT build or with `ThreadMode::Single`, concurrent
    /// calls are undefined behavior. See [`THREADING.md` section 2.1][threading].
    ///
    /// Prefer one thread owning each worker's progress loop. To wake that loop
    /// from other threads, use [`Self::arm`] and [`Self::get_efd`] rather than
    /// polling from multiple callers. Debug builds panic if this method is
    /// re-entered concurrently on the same worker, except on a worker owned
    /// by a [`MultiWorker`](crate::worker::MultiWorker), where UCX granted
    /// `ThreadMode::Multi` and concurrent progress is the documented use.
    ///
    /// [threading]: https://github.com/SedahsDev/ucx-rs/blob/master/THREADING.md#21-progress-under-multi-is-a-spinlock-not-a-free-for-all
    pub fn progress(&self) -> bool {
        #[cfg(debug_assertions)]
        let _progress_guard =
            (!self.concurrent_progress).then(|| ProgressGuard::new(&self.progressing));
        let progress = unsafe { ucp_worker_progress(self.handle) };
        progress > 0
    }

    /// Print worker diagnostics to `fd`. Invalid descriptors are ignored.
    pub fn print_info(&self, fd: std::os::fd::RawFd) {
        let _ = crate::config::with_file_stream(fd, |stream| {
            // SAFETY: self owns a live worker and stream is valid for this call.
            unsafe { ucp_worker_print_info(self.handle, stream.cast()) };
        });
    }

    pub fn create_ep(&self, ep_params: ep::Params<'_>) -> Result<Ep, Status> {
        let mut ep_params = ep_params;
        ep_params.handle.conn_request = ep_params.conn_request_ptr();
        Ep::new(ep_params, self)
    }

    /// Flush outstanding operations on this worker.
    ///
    /// UCX may make progress while servicing this call. Concurrent calls on a
    /// `ThreadMode::Multi` worker are safe but contended in an MT-enabled
    /// UCX build; in a non-MT build or `ThreadMode::Single`, concurrent
    /// access is undefined behavior. See [`THREADING.md` section 2.1][threading].
    /// Prefer a single owner for the worker's progress loop and use
    /// [`Self::arm`] plus [`Self::get_efd`] to wake it from other threads.
    ///
    /// [threading]: https://github.com/SedahsDev/ucx-rs/blob/master/THREADING.md#21-progress-under-multi-is-a-spinlock-not-a-free-for-all
    ///
    /// A deferred flush is an [`crate::OwningRequest`] driven by the shared
    /// progress loop. `params` contributes flags, callback and user data;
    /// request allocation is controlled here. A flush that completes inline
    /// returns `Immediate(())` without invoking the callback, and UCX does not
    /// honor `NO_IMM_CMPL` for flushes.
    pub fn flush(&self, params: &RequestParam) -> Result<crate::ep::OpCompletion<'_>, Status> {
        let raw = crate::completion::owned_op_param(params);
        // SAFETY: live worker; the request carries no buffer.
        unsafe {
            crate::completion::status_ptr_with_data(
                ucp_worker_flush_nbx(self.handle, &raw),
                (),
                self,
            )
        }
    }

    /// Receive the data described by an active-message callback descriptor
    /// into `buffer`, taking ownership of it.
    ///
    /// UCX takes ownership of `data_desc` once the receive is posted,
    /// including when the operation then fails (`AmRecvDataError::data_desc`
    /// is `None`). The one exception is a `buffer` rejected **before** posting
    /// (its memory handle fails the pre-post check described at
    /// [`crate::OwnedBuf::memh`]: wrong context, range or memory type): UCX
    /// never saw the descriptor, so the error hands it back in
    /// `AmRecvDataError::data_desc` and the caller still owns it. Retry with
    /// another buffer, or release it: [`Worker::am_data_release`] outside the
    /// AM callback, or return anything but `UCS_INPROGRESS` from the callback
    /// if this is called inside it, so UCX releases it (for a rendezvous
    /// descriptor the release is what completes the sender). The filled
    /// buffer comes back from
    /// [`crate::Completion::Immediate`] or [`crate::OwningRequest::try_complete`].
    /// `params` contributes flags only: a callback or user data is ignored
    /// (the receive member of UCX's callback union has a different signature
    /// than `RequestParamBuilder::send_callback`), and datatype, reply buffer,
    /// receive info, memory handle, memory type, and request allocation are
    /// controlled here. The received length is not reported; use the `length`
    /// passed to the AM callback, and size `buffer` to it (a zero-length
    /// buffer on a rendezvous descriptor makes UCX drop the payload).
    ///
    /// Do not drop a pending completion inside the AM callback: its `Drop`
    /// fail-safe progresses the worker.
    ///
    /// The safe [`Worker::am_register_handler`] already receives rendezvous
    /// messages itself; this is for raw handlers ([`Worker::am_register`]).
    ///
    /// # Safety
    ///
    /// `data_desc` must be the `data` pointer of an AM callback invocation on
    /// this worker whose `recv_attr` had `UCP_AM_RECV_ATTR_FLAG_RNDV` or
    /// `UCP_AM_RECV_ATTR_FLAG_DATA` set, that callback must have returned
    /// `UCS_INPROGRESS` (or this is called from inside it), and the descriptor
    /// must not have been consumed already: not released (`ucp_am_data_release`
    /// / [`Worker::am_data_release`]) and not posted by an earlier call of this
    /// method. A call whose error handed it back in
    /// `AmRecvDataError::data_desc` did not post it, so it may be passed again.
    /// UCX dereferences it as its internal descriptor.
    ///
    /// For a rendezvous descriptor, `buffer.len()` must be at least the
    /// `length` the AM callback reported (UCX asserts it covers the message),
    /// or zero to drop the payload.
    pub unsafe fn am_recv_data<D: crate::OwnedBufMut>(
        &self,
        data_desc: NonNull<std::ffi::c_void>,
        mut buffer: D,
        params: &RequestParam,
    ) -> Result<crate::Completion<D, crate::OwningRequest<'_, D>>, crate::am::AmRecvDataError> {
        let raw = match crate::completion::owned_recv_data_param(params, &buffer, self) {
            Ok(raw) => raw,
            Err(status) => {
                return Err(crate::am::AmRecvDataError {
                    status,
                    data_desc: Some(data_desc),
                })
            }
        };
        // SAFETY: the request (if any) writes only into `buffer`'s stable
        // storage, which the returned value owns until UCX is done.
        unsafe {
            let ptr = ucp_am_recv_data_nbx(
                self.handle,
                data_desc.as_ptr(),
                buffer.as_mut_ptr() as _,
                buffer.len(),
                &raw,
            );
            crate::completion::status_ptr_with_data(ptr, buffer, self).map_err(|status| {
                crate::am::AmRecvDataError {
                    status,
                    data_desc: None,
                }
            })
        }
    }

    /// Release active-message data retained after an AM callback.
    pub fn am_data_release(&self, data: NonNull<std::ffi::c_void>) {
        unsafe { ucp_am_data_release(self.handle, data.as_ptr()) }
    }

    /// Worker fence — ensures ordering of operations.
    ///
    /// This is `ucp_worker_fence`, which can block. With UCX's default
    /// `UCX_FENCE_MODE=auto` and the protocol layer on (the 1.20 default),
    /// UCX resolves the mode to `strong` (`ucp_context.c`), and a strong fence
    /// is a full remote flush waited for inside the call. Under
    /// `ThreadMode::Multi` UCX holds the worker lock for that whole wait
    /// (`rma/flush.c`: `ucp_worker_fence` enters the worker critical section
    /// around `ucp_rma_wait`), so other threads cannot use the worker until
    /// it returns. [`MultiWorker::fence`](crate::worker::MultiWorker::fence)
    /// does not call this for that reason.
    pub fn fence(&self) -> Result<(), Status> {
        crate::status_to_result(unsafe { ucp_worker_fence(self.handle) })
    }

    /// Arm the worker for asynchronous completion.
    ///
    /// In the single-threaded model, progress the worker, arm it, then poll or
    /// epoll [`Self::get_efd`] and call [`Self::wait`]. Repeat after wakeup.
    pub fn arm(&self) -> Result<(), Status> {
        crate::status_to_result(unsafe { ucp_worker_arm(self.handle) })
    }

    /// Wait for an asynchronous event on the worker.
    ///
    /// Pair this with [`Self::arm`] and a progress loop; it blocks for a UCX
    /// event but does not perform worker progress itself.
    pub fn wait(&self) -> Result<(), Status> {
        crate::status_to_result(unsafe { ucp_worker_wait(self.handle) })
    }

    /// Wait for an asynchronous event with memory hint.
    ///
    /// # Safety
    /// The `address` pointer is used as a memory hint by the runtime.
    pub unsafe fn wait_mem(&self, address: *mut std::os::raw::c_void) {
        ucp_worker_wait_mem(self.handle, address);
    }

    /// Signal the worker to wake up from [`Self::wait`].
    pub fn signal(&self) -> Result<(), Status> {
        // SAFETY: self.handle is a live worker handle.
        crate::status_to_result(unsafe { ucp_worker_signal(self.handle) })
    }

    /// Get the event file descriptor for the worker.
    ///
    /// Poll or epoll this fd after [`Self::arm`], then call [`Self::wait`] and
    /// resume the single-threaded progress loop when it becomes readable.
    pub fn get_efd(&self) -> Result<i32, Status> {
        let mut fd: std::os::raw::c_int = -1;
        crate::status_to_result(unsafe { ucp_worker_get_efd(self.handle, &mut fd) }).map(|()| fd)
    }

    /// Query worker attributes.
    ///
    /// Field masks:
    /// - UCP_WORKER_ATTR_FIELD_THREAD_MODE = 1
    /// - UCP_WORKER_ATTR_FIELD_ADDRESS = 2
    /// - UCP_WORKER_ATTR_FIELD_ADDRESS_FLAGS = 4
    /// - UCP_WORKER_ATTR_FIELD_MAX_AM_HEADER = 8
    /// - UCP_WORKER_ATTR_FIELD_NAME = 16
    /// - UCP_WORKER_ATTR_FIELD_MAX_INFO_STRING = 32
    pub fn query(&self, mask: WorkerAttrFields) -> Result<WorkerAttr, Status> {
        // SAFETY: UCX fills only fields selected by the documented mask.
        let mut attr: ucp_worker_attr = unsafe { std::mem::zeroed() };
        attr.field_mask = mask.bits();
        // SAFETY: self.handle is a live worker and attr is valid for UCX to fill.
        crate::status_to_result(unsafe { ucp_worker_query(self.handle, &mut attr) }).map(|()| {
            let name = if mask.contains(WorkerAttrFields::NAME) {
                // SAFETY: UCX documents NAME as a NUL-terminated fixed-size array.
                Some(
                    unsafe { std::ffi::CStr::from_ptr(attr.name.as_ptr()) }
                        .to_string_lossy()
                        .into_owned(),
                )
            } else {
                None
            };
            WorkerAttr {
                thread_mode: mask
                    .contains(WorkerAttrFields::THREAD_MODE)
                    .then(|| crate::ThreadMode::from_ffi(attr.thread_mode)),
                address: mask
                    .contains(WorkerAttrFields::ADDRESS)
                    .then_some(WorkerAddressAttr {
                        address: attr.address,
                        length: attr.address_length,
                    }),
                address_flags: mask
                    .contains(WorkerAttrFields::ADDRESS_FLAGS)
                    .then_some(attr.address_flags),
                max_am_header: mask
                    .contains(WorkerAttrFields::MAX_AM_HEADER)
                    .then_some(attr.max_am_header),
                name,
                max_info_string: mask
                    .contains(WorkerAttrFields::MAX_INFO_STRING)
                    .then_some(attr.max_debug_string),
            }
        })
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct WorkerAttrFields: u64 {
        const THREAD_MODE = 1 << 0;
        const ADDRESS = 1 << 1;
        const ADDRESS_FLAGS = 1 << 2;
        const MAX_AM_HEADER = 1 << 3;
        const NAME = 1 << 4;
        const MAX_INFO_STRING = 1 << 5;
    }
}

pub struct CpuSet(pub(crate) ucs_cpu_set_t);

impl std::fmt::Debug for CpuSet {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("CpuSet").finish_non_exhaustive()
    }
}
