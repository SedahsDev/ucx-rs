# Changelog

## Unreleased

### Added

- **`Worker::am_register_handler_sync`** (#244). New lock-free AM handler
  registration taking a `Fn + Send + Sync` closure: the trampoline invokes it
  with no mutex. The existing `am_register_handler`/`FnMut` path keeps its
  mutex and is unchanged. Adds `am::tests::sync_handler_receives_self_am`.

- **Fetching bitwise AND/OR (`amo_fand32/64`, `amo_for32/64`) (#239).**
  Same signatures and owned-fetch path as `amo_fxor*`: the request owns the
  operand and the reply slot, and completion is the old remote value.
  Opcode is `AtomicOp::And` / `Or` (`UCP_ATOMIC_OP_AND` / `OR`:
  `Result=Y; Y&=X` / `Y|=X`). A loopback test pinned to `TLS=self` checks
  the old value and that AND, OR, and XOR leave different post-values on
  the same inputs. `TLS=tcp` has no RMA or atomics; `UCX_ATOMIC_MODE=guess`
  does not add them.

- **`worker::MultiWorker` / `worker::MultiEp` — `Send + Sync` without a
  crate lock (#236).** For a worker UCX *granted* `ThreadMode::Multi`.
  `MultiWorker::new` queries the granted mode and refuses anything else
  with `UCS_ERR_INVALID_PARAM` (same shape as `StWorker::new` refusing
  non-Single). A UCX built without `--enable-mt` (UCX's configure
  default) grants `Single` for a `Multi` request, so there `new` always
  refuses. `MultiWorker` holds the `Worker` in an `Arc` with no mutex;
  `progress`, `with_worker` and `worker()` take no lock. Every wait —
  `flush`, `fence`, `wait_request`, `MultiEp::flush`, `MultiEp::close` —
  is a non-blocking post followed by a `progress()` + status-check loop on
  the calling thread, so a thread waiting on a silent peer does not stop
  other threads' calls on the same worker (the `MtWorker::with_worker`
  shape holds its mutex across such a wait). Neither the blocking
  `ucp_worker_flush` nor `ucp_worker_fence` is called: UCX 1.20 waits
  inside both while holding the worker lock, and with the default
  `UCX_FENCE_MODE=auto` + protocol layer the fence resolves to `strong`,
  which is a flush — so `MultiWorker::fence` is a flush loop too.
  `MultiEp` holds a clone of its worker, so it is always closed before the
  worker is destroyed. `Worker::progress`'s debug-only concurrent-entry
  panic is skipped for a worker owned by a `MultiWorker`.
  Plain `Ep` and `StWorker` stay `!Send + !Sync`, `Worker` stays
  `!Send + !Sync`, `MtWorker` is unchanged.
  - Tests (`worker::multi::tests`): two threads on one `MultiWorker` — A
    blocked in `flush` on a put to a tcp peer that is not progressing, B
    calls `progress()`, posts and completes a put on a loopback endpoint of
    the same worker, flushes and closes it, and returns while A is still
    blocked; then the peer progresses and A's flush completes. Refusals of
    Single and Serialized workers, the granted-not-requested check (runs on
    MT and non-MT UCX), idle flush/fence/`wait_request`, and a contrast test
    that `MtWorker::with_worker` still holds its mutex. The MULTI tests skip
    on a UCX that does not grant MULTI, or fail with `UCXRS_REQUIRE_MT=1`.
  - CI: new job "MultiWorker (UCX 1.20.0 --enable-mt)" builds the pinned
    tarball with `--enable-mt` and runs the tests with
    `UCXRS_REQUIRE_MT=1` (debug and release), plus the full suite.
  - `threading_assert.rs` pins `MultiWorker: Send + Sync` and
    `MultiEp: Send + Sync`; `compile_fail` doctests in `worker/multi.rs`
    pin `Ep: !Send + !Sync`, `StWorker: !Send + !Sync`, `Worker: !Sync`.
  - Docs: `Worker::fence` now says it can wait holding UCX's worker lock
    under MULTI; `THREADING.md` §1/§3/§5 and the crate threading docs list
    the new types.

- **`worker::StWorker` — single-thread handle.** The lock-free
  counterpart of `MtWorker` for workers UCX granted
  `ThreadMode::Single`: holds the `Worker` directly (an `Arc`, so clones
  share one worker) with **no mutex and no locking on any call**.
  `StWorker::new` mirrors `MtWorker::new` — it queries the *granted*
  thread mode (`Worker::query` + `WorkerAttrFields::THREAD_MODE`) and
  accepts ONLY `Single`; anything else is refused with
  `UCS_ERR_INVALID_PARAM` (and a refused worker is dropped, running its
  usual flush-and-destroy `Drop`). `StWorker::with` runs a closure
  against a plain `&Worker` with no lock, and `StWorker::worker()`
  lends the reference directly. `StWorker` is deliberately **`!Send +
  !Sync`**: UCX grants `Single` mode for single-threaded,
  **master-thread-only** use (the worker is valid only on its creating
  thread, with no internal locking), so safe `Send`/`Sync` impls would
  let the single-thread contract be violated through safe code — they
  are the promises this type cannot keep. Every clone must be created,
  used, and dropped on the worker's creating thread, and the last clone
  must be dropped before the UCX context is cleaned up. The inverse of
  `MtWorker`'s lock-justified impls; a consumer that wants a
  multi-threaded surface makes its own audited assertion at its own
  boundary. `MtWorker` is untouched. Tests: a Single worker wraps (and
  is still refused by `MtWorker`), a Serialized worker is refused,
  progress through both accessors, and the threading-assert matrix pins
  `StWorker: !Send + !Sync`.

- **Post-semantics AMO family (#234).** `Ep` gains `amo_add64_post`,
  `amo_xor64_post`, `amo_and64_post`, `amo_or64_post` (and the 32-bit
  `amo_*32_post` twins): safe wrappers for `ucp_atomic_post`, the API the
  request-based family does not cover. The existing `amo_add64` /
  `amo_xor64` / ... wrap `ucp_atomic_op_nbx` and return a request whose
  completion must be driven. The post family returns `Result<(), Status>`
  with no `RequestParam` and no request handle; `worker` is kept for the
  same endpoint/worker affinity check as the request-based AMOs. SWAP and
  CSWAP are fetch-family operations and have no post flavor (UCX's
  `ucp_atomic_post_op_t` covers only ADD/AND/OR/XOR, 32 and 64 bit).
  Semantics (verified against the UCX 1.20 libucp): the call returns after
  the operation reaches LOCAL completion (libucp runs a `ucp_rma_wait`
  progress loop on its internal request, so `Ok(())` is *locally
  complete*, not *remotely landed*), and because it progresses the worker
  internally it must not be called from a UCX callback. The target becomes
  remotely visible at the next `Ep::flush` / `Worker::flush` — the OSHMEM
  post-then-quiet model, minus per-op handle bookkeeping.
  - Loopback tests (UCX_TLS=self): each op/width posts many AMOs and one
    flush lands them all, plus a mixed post/request test on one target
    (`rma::ep_ops::tests::amo_post_*`).
  - `tests/amo_post_dvm.rs`: cross-PE ring under a PMIx DVM
    (`prterun -np 3 cargo test --test amo_post_dvm`); each rank posts
    256+7+32+32 AMOs to its successor's UCX-allocated memory, flushes once,
    then waits for its *predecessor's* done marker (the PE that writes
    this rank's targets — at size > 2 the successor and predecessor are
    different ranks) before verifying its own targets. Info files are
    removed after the exchange; done markers are intentionally retained
    (the writer cannot know when the reader has observed them, and the
    exchange dir is keyed by PMIX_NAMESPACE so a stale marker can never
    satisfy a future run's wait). Skips itself without a DVM.
  - Error path: signature tests assert status-only returns, and a
    wrong-worker post panics on the affinity check before any FFI call.

### Migration: owned-data completion (#211)

Every non-blocking operation now takes ownership of its data and returns
`Completion<D, R>`. That's `Immediate(data)`, or `Pending(request)`, where the
request owns the data until UCX completes it. Drive all your requests with one
shared loop: `worker.progress()`, then `try_complete` each request in flight.
See the crate docs ("Owned-data model") and `examples/owned_pipeline.rs`. This
replaces the borrowing guards from #112, whose buffers could be freed while UCX
was still using them. Freeing an in-flight request does not stop the operation
(#68).

Posting methods return `Result<_, Status>`; the table's After cells show the
success type unless spelled out (the `am_recv_data` row keeps its full `Result`
because `unsafe` matters there).

| Before | After |
|---|---|
| `Ep::rma_put(&[u8], ..)` / `rma_get(&mut [u8], ..)` → `RmaRequest` | `rma_put(&worker, D: OwnedBuf, ..)` / `rma_get(&worker, D: OwnedBufMut, ..)` → `Completion<D, OwningRequest<'w, D>>` (#204) |
| `Ep::tag_send(&[u8], ..)` / `Worker::tag_recv(&mut [u8], ..)` → `TagRequest`; `Ep::tag_send_sync(&[u8], ..)` → bare `Pending` | owned `D` → `Completion<D, OwningRequest>` (both sends) / `Completion<(D, TagInfo), TagRecvRequest>`; `tag_msg_recv` consumes the `MessageHandle` and returns `TagMsgRecvError` (#205) |
| `Ep::stream_send` / `stream_recv` → `StreamRequest` | owned `D` → `Completion<D, OwningRequest>` / `Completion<(D, usize), StreamRecvRequest>` (#205) |
| `Ep::am_send(&[u8], &[u8], ..)` → `AmRequest` | `am_send(&worker, id, H, P, ..)` → `Completion<(H, P), OwningRequest>` (#206) |
| `Worker::am_recv_data(desc, &mut [u8], ..)` | `unsafe fn am_recv_data(desc, D: OwnedBufMut, ..)` → `Result<Completion<D, OwningRequest<'_, D>>, am::AmRecvDataError>` (#206, #214; error type #210) |
| fetch AMOs with a borrowed reply (`FetchAmoRequest<'w, 'a, T>`) | `amo_f*` → `FetchAmoCompletion<'w, T>`, which returns the old value; no-fetch AMOs → `AmoCompletion<'w>` (#207) |
| `Ep::flush(&params)`, `Worker::flush(&params)` → `Pending` | `Ep::flush(&worker, &params)`, `Worker::flush(&params)` → `ep::OpCompletion<'w>` (#208) |
| `Ep::close(&worker, flags: u32)` → `Pending` | `Ep::close(&worker, CloseMode::{Flush, Force})` → `Result<OpCompletion, CloseError>` (#208) |
| `Ep::modify(&params)` | `Ep::modify(&worker, &params)` → `OpCompletion` (#208) |
| `Pending::wait`, `Worker::wait_request`, `Worker::cancel_request`, `MtWorker::{wait_request, cancel_request, flush}`, guard `free()` methods | **removed**. Drive the shared loop instead. `OwningRequest::cancel` marks a request canceled. With `MtWorker`, complete requests inside `with_worker` using `w.progress()` (#208) |
| `Ep::disconnect_nb` | **removed**. Use `close(&worker, CloseMode::Force)` (#208) |
| `RemoteKey` | `RemoteKey<'ep>` borrows its endpoint. Drop the key before closing the endpoint (#223) |
| `Ep::tag_send_ptr` / `Worker::tag_recv_ptr` / `Ep::rma_put_ptr` / `Ep::rma_get_ptr` (`unsafe`, raw or device pointer, caller-set `memory_type`) → `Pending` | **removed** (#210). Wrap the memory in an owner that implements `OwnedBuf` (+ `OwnedBufMut`) and reports `memory_type()`, then use the owned `tag_send` / `tag_recv` / `rma_put` / `rma_get`. Use `memh::AllocatedBuf` for UCX-allocated (e.g. CUDA) memory, or `memh::RegisteredBuf` to keep a registration with the buffer |
| `Pending` | kept only as the return type of the low-level `status_ptr_to_result` |

Behaviors to know:
- **`cancel()` is not a general abort.** UCX 1.18–1.22 honors it only for tag receives. A software tag receive completes inside the `cancel()` call; an offloaded one completes from a later progress call. Usually the status is `UCS_ERR_CANCELED` and the data comes back in `Failed`, but cancel never forces it: an already-matched receive keeps its normal transfer outcome (not necessarily success), and an offloaded cancel that loses the race to a software rendezvous completes with that rendezvous' status. Sends, RMA, AMO, AM, stream and flush ignore cancel. Use `CloseMode::Force` to abort an endpoint's operations.
- **`CloseMode::Force` needs `ErrorHandlerMode::Peer`.** `self`/`shm` can't provide it (`UCS_ERR_UNREACHABLE`). Without Peer, UCX refuses Force and the endpoint comes back in `CloseError::ep`.
- **`Drop` of a pending request** cancels it and progresses up to `DROP_PROGRESS_BUDGET` times, then **leaks** the request and its data. Destroying the worker after such a leak can hit UCX's own assertions (SIGABRT). Drain requests instead of dropping them.
- **Never progress the worker, or drop a pending request, from a UCX callback.**
- **Flush covers RMA and AMO**, not unmatched rendezvous tag sends.
- **Buffers must have stable addresses** (`OwnedBuf`: `Vec<u8>`, `Box<[u8]>`, `Box<[u8; N]>`, `'static` data, `memh::RegisteredBuf`, `memh::AllocatedBuf`).
- **Buffers carry their memory type and registration** (#210). Every owned operation passes `OwnedBuf::memory_type()` (UCX detects it if `Unknown`) and `OwnedBuf::memh()` to UCX, so a caller-built `RequestParam` can no longer claim the wrong memory type for a buffer.

### Changes

- **Bindings, tests, CI (#231):** follow-ups from the #210 / #132 reviews.
  - `src/bindings.rs` is regenerated with bindgen 0.72.1 from the UCX
    **1.19.0** release headers, the supported minimum. Before, it came from
    1.18 headers (`UCP_API_MINOR = 18`). `Context::new` now asks
    `ucp_init_version` for API 1.19, so a 1.18 or older library logs UCX's
    "UCP API version is incompatible" warning, which is correct now. No UCX
    item was added or removed. The only other difference is glibc's
    `_IO_FILE`, which is now opaque, as `build.rs` already asks of bindgen
    (its `_flags2` bitfield accessors are gone). `build.rs` now passes the
    crate's `rust-version` to bindgen (`.rust_target(..)`). bindgen 0.72
    otherwise targets the newest stable and writes `unsafe extern "C"`
    blocks, which the MSRV (1.78) rejects.
  - `completion::tests::immediate_send_returns_data` runs everywhere again.
    #232 skipped it unless the environment's `UCX_TLS` started with `self`,
    so it no longer ran in CI. It now pins `UCX_TLS=self,cuda_copy` through
    `ucp_config_modify` (new `tests::setup_with_tls`). `self` gives the inline
    completion, and `cuda_copy` keeps the CUDA memtype cache active on a
    CUDA-enabled UCX, so the test still guards the #210 `Host` short-path fix.
  - `Worker::am_recv_data` docs: the broken intra-doc link from #232
    (`crate::MemHandle::check_covers`, which is neither at the crate root nor
    public) now points at `OwnedBuf::memh`. The `# Safety` text says which
    descriptors count as consumed (released, or posted by an earlier call),
    and that one handed back in `AmRecvDataError::data_desc` may be passed again.
  - CI: Tier 0 runs `RUSTDOCFLAGS=-D warnings cargo doc --no-deps`, so broken
    intra-doc links fail the build. The smoke job's UCX build also adds
    `--without-mad --without-ugni` (cache rev 3).

- **CI (#131, #113):** the RMA smoke-test job now builds UCX 1.20.0 from the
  release tarball (sha256-pinned) and caches `/opt/ucx-1.20.0` with
  `actions/cache`, instead of installing Ubuntu 24.04's `libucx-dev` (1.16.0,
  below the supported 1.19 minimum). A step checks `ucx_info -v` reports 1.20.0
  before the test runs. Every CI job that runs tests now uses UCX 1.20 or 1.22.
- **Build, CI (#132, #113):** `UCX_GENERATE_BINDINGS=1` is now strict, and CI's
  Tier 1 job (UCX 1.22.0) builds, lints and tests with it.
  - The UCX version guard never ran before. Its C probe could not compile: it
    called `ucp_get_version()` with no arguments and used the result
    (`unsigned version = ucp_get_version();`), but the function is
    `void ucp_get_version(unsigned *, unsigned *, unsigned *)` (`too few
    arguments`). It also decoded the value with `/ 10000`, which doesn't
    match `UCP_VERSION`'s `<< 24 | << 16` layout, and never linked `libucp`.
    So the guard always printed "skipping version validation". It now reads
    `UCP_API_MAJOR`/`UCP_API_MINOR` from `ucp_version.h` (the headers bindgen
    reads), so nothing is compiled or linked. It runs before bindgen and panics
    outside 1.19–1.22.
  - A bindgen failure now fails the build. Before, it fell back silently to
    the committed `src/bindings.rs`, so a CI job with the flag set could not
    catch broken bindgen output.
  - `UCX_GENERATE_BINDINGS` is now a `rerun-if-env-changed` input. Toggling it
    used to leave stale bindings in `OUT_DIR`.
  - CI checks the guard both ways: Tier 1 greps the guard's "within supported
    range" line for the 1.22 headers, and a final step expects a build against
    headers claiming 1.16 to fail with "minimum supported is 1.19".
- **New, breaking (#210):** registered and device memory through the owned
  operations, with the same `Completion` / `OwningRequest` types as `Vec<u8>`.
  - `OwnedBuf` gains two provided methods: `memory_type()` (default
    `MemoryType::Unknown`, so UCX detects it) and `memh()` (default `None`).
    Every owned tag, stream, RMA and AM operation now passes them to UCX
    (`UCP_OP_ATTR_FIELD_MEMORY_TYPE` / `UCP_OP_ATTR_FIELD_MEMH`). The safety
    contract adds one promise: a memory type other than `Unknown` must be the
    true type of the storage.
  - Before posting, the memory handle is checked: it must come from the
    worker's context, cover the whole buffer, and match the buffer's memory
    type. Otherwise the post fails with `UCS_ERR_INVALID_PARAM` and nothing
    reaches UCX. (UCX checks only the range, and only in parameter-checking
    builds.) `tag_msg_recv` hands the probed message back on that error.
  - The `Vec<u8>`, `Box<[u8]>`, `Box<[u8; N]>` and `&'static` impls report
    `MemoryType::Host`. On a CUDA-enabled UCX this is what lets a host
    `FORCE_IMM_CMPL` tag send complete inline. Before, UCX had to detect the
    memory type and refused the short path with `UCS_ERR_NO_RESOURCE`
    (`completion::tests::immediate_send_returns_data` failed on UCX 1.20.1
    built `--with-cuda` for every `UCX_TLS` except `self`).
  - New `memh::RegisteredBuf<B>`: `RegisteredBuf::new(&context, buffer)` maps
    the buffer's storage and keeps the handle with it. The handle is unmapped
    before the buffer is dropped, and it can't be unmapped while a request
    owns the buffer. `into_inner` unmaps and returns the buffer.
  - New `memh::AllocatedBuf`: memory allocated and registered by UCX
    (`ucp_mem_map` + `UCP_MEM_MAP_ALLOCATE`), e.g.
    `AllocatedBuf::new(&context, len, MemoryType::Cuda)`. It fails with
    `UCS_ERR_UNSUPPORTED` if UCX allocates a different memory type. CUDA needs a
    current CUDA context on the calling thread, as in any CUDA program.
  - `am_send` accepts only a header that reports `MemoryType::Host`: UCX packs
    the header with a host `memcpy` and never detects its type, so even the
    trait default `Unknown` is rejected (`UCS_ERR_INVALID_PARAM`). All the
    built-in impls report `Host`. The payload carries its own type and handle.
  - **Breaking:** `Worker::am_recv_data` returns `am::AmRecvDataError`
    (`status`, `data_desc`) instead of `Status`. When the buffer is rejected
    before posting, UCX never sees the descriptor, so it comes back in
    `data_desc` for a retry or a release. The release matters: for a
    rendezvous descriptor it is what completes the sender. Once posted, UCX
    owns the descriptor as before (`data_desc: None`). `tag_msg_recv` likewise
    hands the probed message back on that rejection.
  - **Removed** `Ep::tag_send_ptr`, `Worker::tag_recv_ptr`, `Ep::rma_put_ptr`
    and `Ep::rma_get_ptr` (see the migration table). A buffer type that owns
    the memory is the escape hatch now. Unlike a raw pointer, it also makes
    the `OwningRequest` drop fail-safe's leak-on-timeout sound for device memory.
  - Tests: host `AllocatedBuf` (tag eager + rendezvous, runs everywhere),
    registered host buffers (tag eager + rendezvous, RMA put/get,
    `owned_data_param` field checks, rejection of a foreign-context,
    non-covering or wrong-type handle) and an `#[ignore]`d CUDA test (tag
    host→device→host and RMA device→host / host→device, with UCX-allocated
    device memory). Run it with
    `cargo test --lib cuda_device_buffers -- --ignored` on a CUDA-enabled UCX.
- **Docs (#209):** crate-level "Owned-data model" section, `examples/owned_pipeline.rs`
  (many operation kinds, one shared progress loop, subset cancel, flush, close),
  refreshed `THREADING.md`, this migration section, the README example fixed
  (`Config::default()` does not exist), and a broken intra-doc link fixed.
- **Breaking, safety (#223):** `RemoteKey<'ep>` now borrows the `Ep` it was
  unpacked on (`RemoteKey::unpack(&'ep Ep, ..)`, and the deprecated
  `rma::atomic::ep_rkey_unpack`). UCX requires an rkey to be destroyed
  *before* its endpoint (`ucp_rkey_destroy`). Closing or dropping the endpoint
  while a key is alive is now a compile error (E0505, `compile_fail` doctests).
  `Drop` also skips `ucp_rkey_destroy` once the worker is destroyed (`Ep` doesn't
  borrow the worker), leaking the key instead of calling into freed UCX state.
  The safe `RemoteKey::rkey_ptr` returns `UCS_ERR_INVALID_PARAM` once the
  worker is destroyed.
  This fixed `examples/rma_put_get.rs`, which closed its endpoint under a live key.
  - Migration: `drop(rkey)` (after the operations using it are flushed) before
    `ep.close(..)`. Types that stored `RemoteKey` gain a lifetime.
- **Breaking (#208, part of #211):** flush, close and modify are owned,
  data-less operations returning `ep::OpCompletion<'w>` (= `Completion<(),
  OwningRequest<'w, ()>>`), driven by the same shared progress loop as data
  operations. There is no public single-request wait.
  - `Ep::flush(&self, worker, params)`, `Ep::modify(&self, worker, params)`,
    `Worker::flush(&self, params)`.
  - `Ep::close(self, worker, CloseMode)` returns `Result<OpCompletion,
    CloseError>`. The new `CloseMode { Flush, Force }` replaces raw `u32` flags.
    `CloseError::ep` hands the endpoint back when it was not consumed: a wrong
    worker was passed, or `Force` was refused for lack of peer error handling.
  - `CloseMode::Force` completes the endpoint's outstanding operations with
    `UCS_ERR_CANCELED`, which returns their buffers in `Failed`. It requires an
    endpoint created with `ErrorHandlerMode::Peer`, which `self`/`shm` don't
    support.
  - `flush`/`modify`/`close` check that the worker passed in is the
    endpoint's own (by its `alive` Arc identity, not the raw handle, which can be
    reused after a worker is destroyed). Otherwise they fail with
    `UCS_ERR_INVALID_PARAM`.
  - **Removed:** `Pending::wait`, `Worker::wait_request`,
    `Worker::cancel_request`, `MtWorker::wait_request`,
    `MtWorker::cancel_request`, `MtWorker::flush` (post and drive the
    flush inside `MtWorker::with_worker` with `w.progress()`; see its docs, since
    calling `MtWorker::progress` there deadlocks), and `Ep::disconnect_nb` (deprecated UCX API; use
    `close(_, CloseMode::Force)`). Only `status_ptr_to_result` returns `Pending`
    directly. The deprecated raw wrappers (`put_nbx`, `get_nbx`, the atomic
    helpers, `stream_send_nbx`, `stream_recv_nbx`) still return
    `Result<Pending, Status>`.
  - Migration: `ep.close(&worker, 0)` becomes `ep.close(&worker,
    CloseMode::Flush)`, then drive the completion. `ep.flush(&p)` becomes
    `ep.flush(&worker, &p)`.
- **Fix (#214), safety:** the safe AM handler (`Worker::am_register_handler`)
  treated rendezvous data descriptors as payload, an out-of-bounds read from
  safe code. Rendezvous messages are now received into an owned buffer via
  `ucp_am_recv_data_nbx`, and the closure gets the real payload (possibly from a
  later `progress` call). For those messages the closure's status can't reach
  the sender and is ignored. A failed buffer allocation completes the sender
  with `UCS_ERR_NO_MEMORY`.
- **Breaking, safety:** `Worker::am_recv_data` is now `unsafe`. It accepted any
  `NonNull` pointer as a UCX descriptor from safe code.
- **Fix (#219):** `MemHandle::query` sets `field_mask`; it previously returned
  zero address and length for every mapped region.
- **Breaking (#207, part of #211):** all 20 safe AMO entry points own their
  operand and reply storage (new module `rma::amo`).
  - Fetching AMOs (`amo_fadd*`, `amo_fxor*`, `amo_fswap*`, `amo_fcswap*`, 32/64)
    no longer take `reply: &mut T`; they return
    `Completion<T, FetchAmoRequest<'w, T>>` with the old remote value
    (`FetchAmoCompletion<'w, T>`).
  - Non-fetching AMOs (`amo_add*`, `amo_xor*`, `amo_and*`, `amo_or*`,
    `amo_swap*`, `amo_cswap*`) take `&worker` as a new first argument and
    return `Completion<(), AmoRequest<'w>>` (`AmoCompletion<'w>`).
  - The old `FetchAmoRequest<'w, 'a, T>` borrowing guard and the
    callback-based `with_amo_reply` helper are removed.
  - **Fix:** every AMO passed UCX a pointer to its by-value operand on the
    callee's stack. UCX reads the operand until completion (`ucp_atomic_op_nbx`:
    "The user should not modify any part of the buffer ... until the operation
    completes"), so a deferred AMO read a dead stack slot. Operand and reply now
    live in one heap allocation owned by the request.
  - Fetch-CSWAP semantics from #196 are unchanged (swap value in the reply
    buffer on input, old value on output). Tests added for `amo_fcswap32/64`.

- **Breaking (#206, part of #211):** `Ep::am_send(&worker, id, header, data,
  &params)` takes ownership of the header and payload (`OwnedBuf`) and returns
  `Completion<(H, P), OwningRequest<'w, (H, P)>>`; `AmRequest` is removed.
  Byte literals still work (`b"..."`, `b""`).
  - `Worker::am_recv_data(desc, buffer, &params)` takes ownership of the
    receive buffer (`OwnedBufMut`) and returns `Completion<D, OwningRequest<'_,
    D>>`. **Fix:** it previously borrowed `&mut [u8]` and returned a bare
    request, so safe code could free the buffer while UCX wrote into it.
  - `OwnedBuf` is now also implemented for `&'static [u8]` and
    `&'static [u8; N]` (read-only, never moved or freed).
  - `am_recv_data` takes flags only from `params` (callback/user data are
    ignored for the same union-signature reason as tag/stream receives) and
    does not report the received length; use the AM callback's `length`.
  - Known issue: the safe AM handler mishandles rendezvous messages (#214).

- **Breaking (#205, part of #211):** tag and stream operations take ownership
  of their buffers (`OwnedBuf` / `OwnedBufMut`) and return `Completion`.
  `tag::TagRequest` and `stream::StreamRequest` are removed.
  - `Ep::tag_send(&worker, data, tag, &param)` and
    `Ep::tag_send_sync(&worker, data, tag, &param)` (new `worker` and `param`
    arguments) → `Completion<D, OwningRequest<'w, D>>`.
  - `Worker::tag_recv(data, tag, mask, &param)` (the redundant `worker`
    argument is gone) and `Worker::tag_msg_recv(data, message, &param)`
    (consumes the `MessageHandle`) → `Completion<(D, TagInfo),
    TagRecvRequest<'_, D>>`. The receive info comes back with the buffer on
    both the immediate and the deferred path.
  - `Ep::stream_send(&worker, data, &param)` →
    `Completion<D, OwningRequest<'w, D>>`; `Ep::stream_recv(&worker, buffer,
    &param)` → `Completion<(D, usize), StreamRecvRequest<'w, D>>` (bytes
    received).
  - New `RecvRequest<'w, D, I>` (aliases `TagRecvRequest`,
    `StreamRecvRequest`) with the same `try_complete` / `cancel` / `Drop`
    contract as `OwningRequest`.
  - **Fixes:** `tag_send_sync` and `tag_msg_recv` returned a bare request
    that did not borrow the buffer (use-after-free from safe code, #112);
    `tag_recv` wrote through a `*const` pointer; caller `RequestParam`
    datatype/reply/recv-info/memh/memory-type/request fields are now
    controlled by the call.
  - `TagInfo` now derives `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`.
  - Receive ops (`tag_recv`, `tag_msg_recv`, `stream_recv`) take **flags only**
    from `RequestParam`; a callback or user data is ignored. **Fix:** a
    `send_callback` was forwarded into UCX's callback union and invoked as a
    receive callback with a different signature (undefined behavior).
  - `tag_msg_recv` returns `TagMsgRecvError { status, message }`. The probed
    `MessageHandle` is handed back only when UCX provably did not consume it
    (`NO_RESOURCE` under `FORCE_IMM_CMPL`), so it can be retried; on every other
    error it may already be released, and it is not returned. `MessageHandle`
    now derives `Debug`.

- **Breaking (#204, part of #211):** `Ep::rma_put` / `Ep::rma_get` take
  ownership of the buffer and return
  `Result<Completion<D, OwningRequest<'w, D>>, Status>` (`D: OwnedBuf` for put,
  `D: OwnedBufMut` for get, e.g. `Vec<u8>`, `Box<[u8]>`, `Box<[u8; N]>`).
  The `rma::RmaRequest` borrowing guard is removed.
  - Migration: `ep.rma_put(&worker, data.to_vec(), addr, &rkey, &param)`;
    take the buffer back from `Completion::Immediate` or
    `OwningRequest::try_complete` after progressing the worker. A get's
    filled buffer comes back the same way.
  - **Fix:** the owned RMA calls now control the datatype (always contiguous
    bytes), reply buffer, memory handle, memory type, and request-allocation
    fields of the caller's `RequestParam`. Previously a caller datatype such as
    `dt_make_contig(2)` made UCX read `2 * len` bytes from a `len`-byte slice
    (out-of-bounds read from safe code). Flags, callback, and user data still
    apply.
  - `rma_put_ptr` / `rma_get_ptr` (raw and device pointers) were kept here
    and later removed by #210.

- **New (#203, part of #211):** ownership-transferring completion model in
  `ucx_sys::completion` (re-exported at the crate root).
  - `Completion<D, R>`: `Immediate(D)` returns the data at once;
    `Pending(R)` holds an `OwningRequest` that owns it until UCX is done.
  - `OwningRequest<'w, D>`: tied to `&'w Worker`, so it cannot outlive its
    worker. `try_complete(self)` is a non-blocking poll returning
    `Ok(Ok(data))`, `Ok(Err(Failed { status, data }))` (errors, including
    `CANCELED`, hand the data back), or `Err(self)` while in flight.
    `cancel(&mut self)` calls `ucp_request_cancel` (no free, no progress). Only
    tag receives honor it, and a software tag receive completes inside that
    call. There is no public single-request wait.
  - `Drop` is the only progress-until-complete loop: cancel, at most
    `DROP_PROGRESS_BUDGET` (1,000,000) `Worker::progress()` rounds, then free
    and drop the data; on timeout both the request and the data are leaked.
    Never drop an `OwningRequest` inside a UCX callback.
  - `unsafe trait OwnedBuf` / `OwnedBufMut`: data must have a stable address
    across moves (`Vec<u8>`, `Box<[u8]>`, `Box<[u8; N]>`); inline storage
    such as `[u8; N]` or `u64` is rejected at compile time.
  - `unsafe fn status_ptr_with_data` adapts a raw `ucs_status_ptr_t` plus its
    owned data into a `Completion`.
  - `Failed<D>` `Debug`/`Display` show only the status, so `expect` works for
    any buffer type.
  - Operations move onto this model in #204–#208; `Pending` stays until then.

- **Breaking (#130, #112 slice 4):** `Ep::am_send` now returns a
  buffer-borrowing `am::AmRequest<'w, 'a>` guard, following the `TagRequest`
  and `StreamRequest` pattern.
  - The guard borrows the worker and both buffers (header and payload), and
    its `Drop` progresses the worker to completion before releasing the borrows.
  - New guard methods: `check_finished()`, `free()`, `into_inner()`, and `worker()`.
  - Migration: pass the worker as the first argument, e.g.,
    `ep.am_send(&worker, id, &header, &data, &params)`. Use
    `guard.check_finished()` and `guard.free()` instead of direct `Request`
    access. Dropping or reusing either buffer while an AM send is pending
    no longer compiles: this prevents the use-after-free tracked in #112.

- **Breaking (#127, #112 slice 1):** `Ep::rma_put` and `Ep::rma_get` now return
  buffer-borrowing `rma::RmaRequest<'w, 'a>` guards, following the
  `FetchAmoRequest` pattern.
  - The guard borrows the worker and buffer, and its `Drop` progresses the
    worker to completion before releasing the buffer borrow (bounded loop;
    on timeout the request is deliberately leaked).
  - New guard methods: `check_finished()`, `free()`, and `into_inner()`.
  - Migration: pass the worker as the first argument, e.g.
    `ep.rma_put(&worker, &data, ...)` and `ep.rma_get(&worker, &mut buf, ...)`.
    Use `guard.check_finished()` and `guard.free()` instead of direct
    `Request` access. Dropping or reusing the buffer while a request is
    pending no longer compiles: this prevents the use-after-free tracked
    in #112.

- **Fix (#110, slice 1):** Non-fetch AMO wrappers (`amo_add64/32`, `amo_xor64/32`,
  `amo_swap64/32`, `amo_and64/32`, `amo_or64/32`, `amo_cswap64/32`) now pass
  `count=1` and set the datatype internally via `ucp_dt_make_contig`, matching
  UCX's `UCP_AMO_CHECK_PARAM_NBX` requirements. Callers no longer need to set
  `.datatype()` for these operations. Added self-endpoint loopback tests for
  all 12 non-fetch AMO operations.

- UCX version support: 1.19 through 1.22 (inclusive). Versions below 1.19 or above 1.22 are not supported. With `UCX_GENERATE_BINDINGS=1` they are a build-time error (since #132; before that the guard never actually ran).
- **Breaking (#128, #112):** `Ep::tag_send` and `Worker::tag_recv` now return
  buffer-borrowing `tag::TagRequest<'w, 'a>` guards, following the
  `stream::StreamRequest` pattern.
  - The guard explicitly borrows the worker and buffer slice, holds the
    underlying `Request`, and progresses the worker to completion on `Drop`
    before releasing the buffer borrow.
  - New guard methods: `check_finished()`, `free()`, `into_inner()`, and
    `worker()`.
  - Migration: pass the endpoint's `&Worker` as the first argument to
    `Ep::tag_send`. Use `guard.check_finished()` and `guard.free()` instead
    of direct `Request` access, and `guard.worker()` to access the borrowed
    worker. Use `unsafe { guard.into_inner() }` to recover the underlying
    `Request` only if the worker and buffer remain valid until completion.
    Dropping or reusing the buffer while a tag request is pending no longer
    compiles: this prevents the buffer use-after-free tracked in #112.
- **Breaking (#129):** `Ep::stream_send` and `Ep::stream_recv` now return a
  buffer-borrowing request guard, so safe code can no longer drop or reuse the
  buffer while a stream operation is in flight (use-after-free fix, #112 slice 3).
  - New `stream::StreamRequest<'w, 'a>` guard, following the same pattern as
    `rma::FetchAmoRequest`: it borrows the worker and the buffer, and its
    `Drop` progresses the worker to completion before releasing the buffer
    borrow (a bounded progress loop; on timeout the request is deliberately
    leaked rather than freed in flight).
  - `Ep::stream_send(worker, data, param)` now takes the endpoint's `&Worker`
    and returns `Result<Option<StreamRequest<'_, '_>>, Status>` instead of
    `Result<Option<Request>, Status>`.
  - `Ep::stream_recv(worker, buf, param)` now takes the endpoint's `&Worker`
    and returns `Result<StreamRequest<'_, '_>, Status>` instead of
    `Result<(Option<Request>, usize), Status>`. The received length is no
    longer an out-tuple field: read it from `StreamRequest::stream_recv_test()`
    (or keep using `Request::stream_recv_test` on the request extracted with
    `StreamRequest::into_inner`).
  - Migration: pass the worker as the first argument, e.g.
    `ep.stream_send(&worker, &data, &param)?` and
    `let guard = ep.stream_recv(&worker, &mut buf, &param)?;`. Code that kept
    the `Request` and progressed manually can call `guard.check_finished()`
    and `guard.free()`, or `unsafe { guard.into_inner() }` to recover the raw
    `Request` (the buffer must then stay valid until completion). Code that
    dropped the buffer while the request was pending no longer compiles: that
    was the use-after-free this change removes.
- **Breaking (#138):** `Worker::flush_nbx`, `Worker::flush_ep_nbx`, and `Ep::close`
  now return `Result<Pending, Status>` instead of an optional request result.
  - `Pending` enum has two variants: `Complete` (inline completion) and
    `InProgress(Request)` (operation in flight).
  - Migration: replace `if let Some(req) = ...` with `match ... { Pending::InProgress(req) => ..., Pending::Complete => ... }`.
  - Use `Pending::into_request()` to get an optional `Request` if needed, or `Pending::wait(&worker)` for a bounded progress loop.
- Added opt-in, thread-mode-checked `worker::MtWorker` access.
- **Breaking (#73):** `ucs_status_t` no longer appears in the public API.
  - `Status` is `#[repr(transparent)]` and has associated constants for the UCX status codes
    (`Status::OK`, `Status::IN_PROGRESS`, `Status::INVALID_PARAM`, ...).
  - `am::AmRecvCb` callbacks return `Status`; `ep::ErrHandlerCb` and `SendCallback` callbacks
    receive `status: Status`.
  - `Worker::am_register_handler` closures return `Result<(), Status>`; `Ok(())` is reported to
    UCX as `UCS_OK`.
  - Removed the `am::ucs_status_t` re-export.
- **Breaking (#104, #108):** thread modes, memory types and endpoint error-handling modes
  use native enums instead of raw UCX enums.
  - New `ThreadMode`, `MemoryType` and `ErrorHandlerMode` enums, re-exported at the crate
    root. Setters such as `worker::ParamsBuilder::thread_mode`,
    `RequestParamBuilder::memory_type`, `memh::MemMapParamsBuilder::memory_type` and
    `ep::ParamsBuilder::err_mode` take them, and queries such as
    `version::LibAttr::max_thread_level` and `memh::MemAttr::mem_type` return them.
  - Removed the `ucs_thread_mode_t` and `ucs_memory_type_t` re-exports.
  - `ThreadMode` and `MemoryType` are `#[non_exhaustive]`, so variants can be added for
    newer UCX versions; a `match` on them outside this crate needs a wildcard arm.
  - `MemoryType::Unknown` (like leaving the memory type unset) asks UCX to detect the
    memory type. `ThreadMode::Unknown` is not a real thread mode: UCX never grants it, and
    `worker::ParamsBuilder::thread_mode` requests it as `ThreadMode::Multi`.
  - `listener::ListenerParams` used to be a type alias for `listener::ParamsBuilder`. It is
    now a distinct opaque type that only `ParamsBuilder::build()` can produce.
    `ParamsBuilder::build()` returns `ListenerParams` instead of the raw
    `ucp_listener_params`, and `Listener::create_with_params` takes `&ListenerParams`
    instead of `&ParamsBuilder`.
  - Migration: pass `ThreadMode::Multi` (or `Single` / `Serialized`) where code passed
    `ucs_thread_mode_t::UCS_THREAD_MODE_MULTI`, `MemoryType::Cuda` (and so on) where it
    passed `ucs_memory_type_t::UCS_MEMORY_TYPE_CUDA`, and `ErrorHandlerMode::Peer` / `None`
    where it passed `ucp_err_handling_mode_t::UCP_ERR_HANDLING_MODE_PEER` / `_NONE`. Call
    `.build()` on a listener `ParamsBuilder` before `Listener::create_with_params`, and
    replace `ListenerParams::new()` with `ParamsBuilder::new()`.
- **Breaking (#107):** `ucp_mem_advice_t` and `ucp_conn_request_h` no longer appear in the public API.
  - New `MemAdvice` enum with `Normal` and `WillNeed` variants.
  - `memh::MemHandle::advice()` and `memh::MemAdviceParamsBuilder::advice()` take `MemAdvice`
    instead of `ucp_mem_advice_t`.
  - `ep::ParamsBuilder::conn_request()` takes `ConnRequest` by value instead of `ucp_conn_request_h`,
    consuming the request to prevent handle reuse.
  - Removed `ucp_mem_advice_t` from `memh.rs` public scope (it was already unreachable without `unsafe`).
  - Migration: use `MemAdvice::WillNeed` instead of `ucp_mem_advice_t::UCP_MADV_WILLNEED`,
    and pass `ConnRequest` directly to `conn_request()` instead of calling `.as_raw()`.
- **Breaking (#106):** parameter builders now borrow the addresses they point at, so safe code
  can no longer hand UCX a freed socket or worker address.
  - `listener::ParamsBuilder`, `listener::ListenerParamsBuilder` and `listener::ListenerParams`
    have a lifetime parameter (`ParamsBuilder<'a>`); `ParamsBuilder::sockaddr` takes
    `&'a SockAddr`. `Listener::create_with_params` takes `&ListenerParams<'_>`.
  - `ep::ParamsBuilder` and `ep::Params` have a lifetime parameter; `ParamsBuilder::sockaddr`
    takes `&'a SockAddr` and `ParamsBuilder::address` takes `&'a RemoteWorkerAddress`.
    `Ep::new`, `Worker::create_ep` and `MtWorker::create_ep` take `ep::Params<'_>`.
  - Migration: builder chains such as
    `Listener::create_with_params(&worker, &ParamsBuilder::new().sockaddr(&sa).build())` and
    `worker.create_ep(EpParamsBuilder::new().address(&remote).build())` are unchanged. Code
    that names these types in its own signatures or struct fields adds a lifetime (for
    example `ep::Params<'_>`). Code that dropped the `SockAddr` or `RemoteWorkerAddress`
    before the create call no longer compiles: keep the address alive until the listener or
    endpoint has been created (UCX copies it during creation, so it may be dropped after).
- The minimum supported Rust version is now 1.78 (`rust-version`), and CI checks it. The old
  value, 1.63, could never build the crate: the code uses `let`-`else` (Rust 1.65) and
  `std::os::fd` (1.66), the `bindgen` build-dependency needs 1.70, its `rustc-hash` 2.1
  dependency needs 1.77, and the committed `Cargo.lock` (format v4) needs Cargo 1.78.
- Added `Worker::am_unregister(id)` to remove an active-message handler (#99). Closure state of
  handlers registered with `Worker::am_register_handler` is still retained until the worker is
  dropped.
- **Breaking (#77):** the raw AM receive-parameter and stream-poll-entry structs no longer appear
  in the public API.
  - `am::AmRecvCb` callbacks receive `param: *const am::AmRecvParam` (a `#[repr(transparent)]`
    native wrapper) instead of `*const am::ucp_am_recv_param_t`. Read it with
    `AmRecvParam::recv_attr()` (new `am::AmRecvAttr` flags) and `AmRecvParam::reply_ep()`.
  - Removed the `am::ucp_am_recv_param_t` re-export (`am::ucs_status_t` stays until #73).
  - `stream::StreamPollEp` is now a native `#[repr(transparent)]` wrapper instead of a
    re-export of the raw struct, and its fields are private. Create entries with
    `StreamPollEp::default()` and read them with `ep_handle()`, `user_data()` and `flags()`.
  - Migration: in raw AM callbacks replace `*const ucp_am_recv_param_t` with
    `*const AmRecvParam`; replace `entry.ep` / `entry.user_data` / `entry.flags` field reads with
    the method calls.
- **Fix (#126, slice 4 of #110):** the 14 deprecated atomic wrappers in `rma::atomic` now pass
  `count=1` with a proper contiguous datatype (`dt_make_contig(size_of::<T>())`) to
  `ucp_atomic_op_nbx` instead of byte sizes as `count`, which UCX rejected. Function signatures
  are unchanged; the fix is internal to each wrapper body.

## 0.1.0

- Portable `build.rs` (`UCX_PREFIX` / include+lib env vars)
- Consolidated bindgen path with offline fallback
- Example: `version_and_context`
