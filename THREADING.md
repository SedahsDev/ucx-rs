# Threading Model & Send/Sync Inventory

**Date:** 2026-08-23
Scope: `ucx-sys` public wrappers (`src/*.rs`, excluding generated `bindings.rs`).
Companion to the crate-root docs in `src/lib.rs` (`//! # Threading model`).

This document follows the same structure as the pmix-rs THREADING.md so the two
HPC binding crates keep one shared vocabulary.

---

## 1. Strategy (one-liner)

| Layer | Policy |
|--------|--------|
| **Context** | UCX documents `ucp_context_h` as shareable across workers/threads → **`Send + Sync`** target. |
| **Worker** | One owner, one progress loop. **`!Send + !Sync`** today. `ThreadMode::Multi` makes UCX *calls* concurrent-safe, not these Rust values transferable. Shared access goes through `MtWorker` (crate mutex) or `MultiWorker` (granted MULTI only, no crate lock). |
| **Ep** | Bound to its worker's thread. **`!Send + !Sync`**. Drop before worker (enforced by the `worker_alive` guard only as a last-resort net). `MultiEp` is the `Send + Sync` endpoint of a `MultiWorker`. |
| **Request / OwningRequest** | Owned-data requests (`OwningRequest<'w, D>`, `RecvRequest`, `FetchAmoRequest`, `AmoRequest`) borrow their worker and own their data until completion. **`!Send + !Sync`** (asserted in `src/threading_assert.rs`): complete them on the thread that drives the worker. Freeing a raw request handle does not stop the operation (#68), which is why the data lives in the request. |
| **MemHandle / RemoteKey / MemHandleGuard** | Registered-memory handles. `!Send + !Sync` until an audited story exists. `RemoteKey<'ep>` borrows the endpoint it was unpacked on (UCX destroys keys before endpoints, #223). |
| **WorkerAddress / StreamData / MessageHandle** | Borrowed or UCX-owned data guards tied to worker/ep lifetime → **`!Send`** by construction (lifetimes). |
| **Callbacks (AM handler, listener accept/conn)** | Run on the **progress context** — whichever thread calls `Worker::progress()` (or UCX-internal progress under MULTI). No blocking calls in-handler; hop off if needed. |
| **Global FFI mutex** | Not provided. `ThreadMode::Serialized` puts the serialization duty on the application, exactly as UCX does. |

**Anti-patterns (do not introduce):**

- `unsafe impl Send for Worker` without a per-object thread-mode check.
- `PhantomData<*mut u8>` on a type advertised as transferable (the pmix-rs #60 bug class).
- Calling `Worker::progress()`, or dropping a pending owned request (its
  `Drop` progresses), from inside a UCX callback.
- Reaching for a single-request wait: progress the worker once and poll every
  request in flight (`examples/owned_pipeline.rs`).

---

## 2. What UCX itself guarantees

From `ucs/type/thread_mode.h` and `ucp/api/ucp.h`:

* `ThreadMode::Single` — only the creating ("master") thread may access.
* `ThreadMode::Serialized` — multiple threads may access, one at a time.
* `ThreadMode::Multi` — concurrent access where UCX documents it safe.
  Per `ucp.h`, UCP guarantees thread safety for **context-level** calls and,
  under MULTI, for worker operations.

### 2.1 `progress()` under MULTI is a spinlock, not a free-for-all

Verified against UCX source (`src/ucp/core/ucp_worker.c`,
`src/ucs/type/spinlock.h`, `src/ucs/async/async.h`; re-verify when the pinned
UCX version changes):

* In a `--enable-mt` build, `ucp_worker_progress` wraps its body in
  `UCP_WORKER_THREAD_CS_ENTER_CONDITIONAL`. Under `THREAD_MULTI` that expands
  to `UCS_ASYNC_BLOCK(&worker->async)`, which for
  `UCS_ASYNC_MODE_THREAD_SPINLOCK` is `ucs_recursive_spin_lock` — a
  `pthread_spinlock_t`.
* Consequence: concurrent `progress()` callers do not queue politely on a
  mutex; losers **busy-wait** while holding nothing. Each failed acquisition
  is an atomic read-modify-write on the worker's shared lock word, so N
  threads calling `progress()` in a tight loop means N−1 threads burning CPU
  and thrashing one cache line. Throughput collapses as caller count rises;
  single-caller latency also degrades because the spinning itself steals
  memory bandwidth from the thread inside the critical section.
* In non-MT builds (`ENABLE_MT` off) or `SINGLE` mode, the CS macros compile
  out entirely and concurrent `progress()` is simply undefined behavior —
  there is no lock to contend on at all.
* `ucp_context_attr.mt_workers_shared` reports whether the context needs
  internal thread-safety support (workers on different threads).

**Guidance for ucx-rs users:** exactly one thread should own each worker's
progress loop. If multiple application threads need to drive completions,
funnel them through one dedicated progress thread (or use `arm()` +
`get_efd()` wakeup instead of polling), rather than letting several threads
call `Worker::progress()` concurrently — even though MULTI makes that *safe*,
it does not make it *fast* (§2.1).

Consequence for the Rust layer: **thread-mode selection is a property of the
worker at creation** (`worker::ParamsBuilder::thread_mode`), but auto-trait
safety must be decided per *type*, conservatively, at compile time.

---

## 3. Current inventory (verified on master @ 201351c)

The crate declares `unsafe impl Send + Sync` for exactly five types —
`Context` (context.rs), `MtWorker` (worker.rs), `MultiWorker` and `MultiEp`
(worker/multi.rs) and `AmHandler` (am.rs). The
`unsafe impl OwnedBuf`/`OwnedBufMut` blocks in completion.rs are buffer
ownership impls for concrete types (`Vec<u8>`, `Box<[u8]>`, `Box<[u8; N]>`,
`&'static [u8]`, `&'static [u8; N]`), not `Send` impls; their `Send` is derived structurally.
Everything else is derived structurally:

| Type | Derivation | Intended |
|------|-----------|----------|
| `Config` | contains owned `CString`-backed config handle | audit |
| `Params` / builders (`*ParamsBuilder`) | POD + `Option<CString>` | `!Send` (raw pointers in bindgen structs) |
| `Context` | raw `ucp_context_h` with unsafe impl Send+Sync (#56); shared UCX operations use the context mt-lock, while worker creation requires exclusive `&mut Context` access | Send + Sync |
| `Worker` | raw `ucp_worker_h` → `!Send !Sync` | stays `!Send !Sync` (v1) |
| `Ep` | raw `ucp_ep_h` + `Arc<AtomicBool>` → `!Send !Sync` | stays `!Send !Sync` |
| `Request` | `Option<NonNull<c_void>>` → `!Send !Sync` | stays `!Send !Sync` |
| `OwningRequest<'w, D>` | `&'w Worker` + owned `D` → `!Send !Sync` (asserted) | stays `!Send !Sync` |
| `RecvRequest<'w, D, I>` | `&'w Worker` + owned `D` → `!Send !Sync` (not asserted yet) | stays `!Send !Sync` |
| `FetchAmoRequest<'w, T>`, `AmoRequest<'w>` | `OwningRequest` over heap operand/reply slots → `!Send !Sync` (asserted) | stays `!Send !Sync` |
| `RemoteKey<'ep>` | raw rkey + alive flag + `PhantomData<&'ep Ep>` → `!Send !Sync` | stays until audited |
| `MemHandle` | raw memh + context handle → `!Send !Sync` | candidate `Send` after audit |
| `MemHandleGuard<'a>` | `PhantomData<&'a mut [u8]>` → `!Send` | correct as-is |

`src/threading_assert.rs` pins part of this table: `assert_impl_all!` /
`assert_not_impl_any!` over Context, MtWorker, MultiWorker, MultiEp and
AmHandler (Send+Sync) and Worker, StWorker, Ep, Request, RemoteKey, MemHandle,
the owned requests and more (!Send/!Sync). `compile_fail` doctests in
`src/worker/multi.rs` pin `Ep: !Send + !Sync`, `StWorker: !Send + !Sync` and
`Worker: !Sync`. A refactor that silently flips one of those breaks the build.
`Config`, `Params` and `RecvRequest` are not asserted yet — completing the
matrix is roadmap item 1 below.

---

## 4. Progress & callback rules

Callbacks configured by `Worker::am_register` and `Listener::create`/
`create_with_params` run in the progress context: on the thread calling
`Worker::progress()`, or on UCX's internal progress thread under `MULTI`.
Handlers must not block or call back into the same worker. Hop heavy work to an
application thread or channel.

| Rule | Why |
|------|-----|
| Never call `Worker::progress()` concurrently on one worker | Use one owning progress thread per worker. Under MULTI in an MT-enabled build it is *safe* but *slow*: losers busy-wait on a `pthread_spinlock_t` and thrash the shared lock word with atomic RMWs; in non-MT or SINGLE it is UB — see §2.1. Debug builds panic on overlapping entry for diagnostics. |
| Create workers only with exclusive `&mut Context` access | `ucp_worker_create` performs an unprotected cache-on-first-worker read-modify-write of context state; use a single context owner or synchronize it (for example, `Arc<Mutex<Context>>`). |
| Do not block inside an AM recv handler or listener accept callback | Callbacks run in the progress context; blocking stalls all completions on that worker. |
| Hop heavy work off callbacks onto an application thread/channel | Same pattern as pmix-rs `threading::spawn_from_callback`. |
| Never call `Worker::progress()` from a UCX callback, and never drop a pending owned request there | Callbacks already run inside progress; an owned request's `Drop` fail-safe progresses the worker. Move requests out (e.g. to a channel) and complete them in the main loop. |
| Complete requests by progressing once and polling all of them (`try_complete`) | There is no public single-request wait; the shared loop is the only completion model. |
| Drop order: Requests → RemoteKeys → Eps → Listener → Worker → Context | The compiler enforces two edges: requests before their worker (`OwningRequest<'w, _>` borrows `&Worker`) and keys before their endpoint (`RemoteKey<'ep>` borrows `&Ep`). It does **not** enforce requests before endpoints or endpoints before the worker (`Ep` has no lifetime; an in-flight put can outlive `drop(ep)`). For those, `Ep::Drop`'s `worker_alive` guard is a diagnostic safety net, not a license to reorder. |

---

## 5. Roadmap (tracked issues)

1. Compile-time `Send`/`Sync` assertion matrix (`src/threading_assert.rs`,
   `static_assertions` dev-dep) locking the table in §3.
2. Make `Context` (and audited plain-data types) explicitly `Send + Sync`.
3. Document + enforce the per-worker progress-serialization contract in the
   API surface (doc lints; optionally a debug lock under a feature flag).
4. Callback-context documentation and a safe AM-handler trampoline with typed
   user context (hop-off helper parity with pmix-rs `threading.rs`).
5. **Implemented (opt-in):** `worker::MtWorker` provides `Send + Sync` access
   under `ThreadMode::Multi`/`Serialized` with an internal mutex. The
   wrapper verifies UCX's granted thread mode at construction; it does not
   trust the requested mode. Endpoints created through it remain `!Send +
   !Sync` and must stay on the constructing thread or be serialized by the
   caller. Owned-data requests borrow the `&Worker` lent by
   `MtWorker::with_worker`, so post, progress (`w.progress()`, not
   `MtWorker::progress`, which would deadlock) and complete them inside one
   closure. Per-operation
   locking may negate MULTI's parallelism benefit; this is a measured-later
   caveat, not a benchmark claim. A flush waited for inside `with_worker`
   holds the mutex for the whole wait, so `MtWorker` gives SERIALIZED
   access whatever mode UCX granted.
6. **Implemented:** `worker::MultiWorker` / `worker::MultiEp` provide
   `Send + Sync` access with **no crate lock**, only for a worker whose
   *granted* mode is `ThreadMode::Multi` (`MultiWorker::new` queries it and
   refuses anything else with `UCS_ERR_INVALID_PARAM`; a UCX built without
   `--enable-mt` grants `Single` for a `Multi` request, so there it always
   refuses). Every wait (`flush`, `fence`, `wait_request`, `MultiEp::flush`,
   `MultiEp::close`) is post + `progress()` + status check on the calling
   thread, holding no lock between iterations, so a thread waiting on a
   silent peer does not stop other threads' calls on the same worker. It
   never calls the blocking `ucp_worker_flush` or `ucp_worker_fence`: UCX
   1.20 waits inside both while holding the worker lock (`rma/flush.c`;
   `ucp_worker_fence` is a flush in UCX's default `auto` → `strong` fence
   mode), so `MultiWorker::fence` is implemented as a flush. Requests stay
   `!Send + !Sync` and complete on the posting thread. Unit test
   `worker::multi::tests::flush_waiting_on_a_silent_peer_does_not_block_other_threads`
   needs an `--enable-mt` UCX (CI job "MultiWorker (UCX 1.20.0
   --enable-mt)"); elsewhere it skips, or fails with `UCXRS_REQUIRE_MT=1`.
   Of the UCX 1.20.1 entry points these wrappers call that were checked
   (worker, endpoint, RMA, rkey, request, AM-handler and listener calls),
   the ones that do not take the worker lock are lookups
   (`ucp_worker_query`, `ucp_ep_query`, `ucp_ep_print_info`,
   `ucp_ep_evaluate_perf`, `ucp_request_check_status`) plus
   `ucp_worker_release_address` and `ucp_worker_signal` (thread safe by
   design); for those the soundness rests on UCX's documented MULTI
   contract, not on a lock we observed.
