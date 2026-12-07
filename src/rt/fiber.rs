//! Non-blocking Ruby `Fiber::Scheduler` backend with an O(1) shared wake pipe.
//!
//! Each Ruby thread that runs non-blocking Fibers lazily attaches a single
//! GC-managed [`FiberReactor`] to `Thread.current` (invisible hidden ivar)
//! owning **one** OS pipe shared across all concurrent Fibers on that thread,
//! coordinated with a **Leader-Follower** protocol (no auxiliary dispatcher
//! Fiber):
//!
//! 1. The first waiting Fiber claims [`LeaderState::Active`] and directly waits
//!    on `rb_fiber_scheduler_io_wait_readable(read_io)`. Serial (`c = 1`)
//!    requests pay zero extra Fiber creation, `Proc` allocation, `HashMap`
//!    bookkeeping, or `block`/`unblock` overhead.
//! 2. Concurrent Fibers arriving while a Leader is active register in
//!    `waiters` and suspend via `rb_fiber_scheduler_block`.
//! 3. When Tokio tasks finish, they push their tokens into a shared queue and
//!    coalesce wakeups so at most one byte is ever in flight in the pipe
//!    (50 concurrent completions write 1 byte total).
//! 4. When the Leader wakes, it drains the batch and unblocks every completed
//!    Follower via `rb_fiber_scheduler_unblock`. When the Leader itself
//!    completes or is cancelled while Followers remain, [`WaitGuard`] hands off
//!    leadership by promoting one remaining Follower (`LeaderState::Promoted`).
//! 5. Native cancellation (`Async::Task#stop`, `Fiber#raise`, `Timeout`,
//!    `Thread#kill`) unwinds `protect`, immediately aborting the Tokio task via
//!    [`WaitGuard`] and handing off leadership if needed.

use std::{
    cell::RefCell,
    collections::HashMap,
    io::{self, PipeReader, PipeWriter, Read as _, Write as _},
    sync::{Arc, Mutex},
};

use magnus::{
    DataType, DataTypeFunctions, Fiber, KwArgs, RClass, Ruby, TypedData, Value, gc,
    prelude::*,
    rb_sys::{AsRawValue, FromRawValue, protect},
    typed_data::Obj,
    value::{Lazy, LazyId, Opaque},
};
use tokio::{runtime::Runtime as TokioRuntime, sync::oneshot, task::AbortHandle};

use crate::{
    arch::ProcessLocal,
    error::{fiber_wake_pipe_error, interrupt_error, memory_error},
};

/// Maximum buffer capacity retained on an idle thread after a burst spike.
const MAX_IDLE_CAPACITY: usize = 4096;

/// Cached hidden `Thread` instance variable ID (no `@` prefix -> invisible to Ruby).
static REACTOR_IVAR: LazyId = LazyId::new("__wreq_fiber_reactor");

/// Anonymous Ruby class wrapping [`FiberReactor`] instances without exposing a
/// public constant or undefining `::Object`'s allocator.
static REACTOR_CLASS: Lazy<RClass> = Lazy::new(|ruby| {
    if let Ok(class) = RClass::new(ruby.class_object()) {
        class.undef_default_alloc_func();
        class
    } else {
        ruby.class_basic_object()
    }
});

/// Return the active `Fiber::Scheduler` for the current non-blocking Fiber,
/// or `None` when running in a regular thread or blocking Fiber.
#[inline]
pub(super) fn current_scheduler(ruby: &Ruby) -> Option<Value> {
    let _ = ruby;
    #[allow(unsafe_code)]
    // SAFETY: Called on a Ruby thread holding the GVL. `rb_fiber_scheduler_current`
    // returns `Qnil` when no scheduler is active or the current fiber is blocking,
    // and otherwise returns a valid Ruby VALUE rooted in the current thread.
    let raw = unsafe { rb_sys::rb_fiber_scheduler_current() };
    if raw == rb_sys::Qnil as rb_sys::VALUE {
        return None;
    }

    #[allow(unsafe_code)]
    // SAFETY: `raw` is a non-nil Ruby VALUE returned by CRuby on this thread.
    Some(unsafe { Value::from_raw(raw) })
}

/// Spawn `make_future` onto `runtime` and suspend only the current Fiber via
/// `scheduler` until it finishes or the Fiber is cancelled.
///
/// # Errors
///
/// Returns `Wreq::ForkError` if the thread reactor was inherited across fork,
/// `IOError` if the shared wake pipe cannot be created or wrapped,
/// `Wreq::InterruptError` if the spawned task terminates without producing a
/// result, or the original Ruby exception/jump if the Fiber is cancelled.
pub(super) fn block_on_with<F, Fut>(
    ruby: &Ruby,
    runtime: &TokioRuntime,
    scheduler: Value,
    make_future: F,
) -> Result<Fut::Output, magnus::Error>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future + Send + 'static,
    Fut::Output: Send + 'static,
{
    let reactor = get_or_init_reactor(ruby)?;
    let shared = reactor.native.get(ruby)?.shared.clone();

    // Claim a monotonic token and either take the single Leader slot directly
    // (avoiding `Fiber.current` and `HashMap` on the `c = 1` fast path) or
    // register as a Follower waiter.
    let (token, mut is_leader) = {
        let mut state = reactor
            .state
            .try_borrow_mut()
            .map_err(|_| memory_error(ruby))?;
        let token = state.next_token;
        state.next_token = state.next_token.wrapping_add(1);
        if state.leader == LeaderState::None {
            state.leader = LeaderState::Active(token);
            (token, true)
        } else {
            state
                .waiters
                .insert(token, Opaque::from(ruby.fiber_current()));
            (token, false)
        }
    };

    // Arm the guard immediately after registering so any subsequent exit
    // releases leadership or removes the Follower entry.
    let mut wait_guard = WaitGuard {
        ruby,
        reactor,
        scheduler,
        token,
        abort_handle: None,
        armed: true,
    };

    let (tx, mut rx) = oneshot::channel();
    let task_shared = shared.clone();
    let handle = runtime.spawn(async move {
        // Declared before `tx` so on normal return OR panic unwind `tx` drops
        // first (closing the oneshot) and `NotifyOnDrop` wakes Ruby second.
        let _notify = NotifyOnDrop {
            shared: task_shared,
            token,
        };
        let tx = tx;
        let output = make_future().await;
        let _ = tx.send(output);
    });
    wait_guard.abort_handle = Some(handle.abort_handle());

    let read_io = ruby.get_inner(reactor.read_io);
    let blocker = ruby.get_inner(reactor.blocker);

    loop {
        match rx.try_recv() {
            Ok(output) => {
                wait_guard.disarm();
                return Ok(output);
            }
            Err(oneshot::error::TryRecvError::Closed) => {
                wait_guard.disarm();
                return Err(interrupt_error(ruby));
            }
            Err(oneshot::error::TryRecvError::Empty) => {}
        }

        if !is_leader {
            is_leader = try_assume_leadership(ruby, reactor, token)?;
        }

        if is_leader {
            // Drain any tokens/wake byte that arrived before entering
            // `io_wait_readable` (e.g., eager completions or completions during
            // leadership handoff) and unblock ready Followers first.
            dispatch_ready_tokens(ruby, &mut wait_guard, &shared, scheduler, blocker)?;

            match rx.try_recv() {
                Ok(output) => {
                    wait_guard.disarm();
                    return Ok(output);
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    wait_guard.disarm();
                    return Err(interrupt_error(ruby));
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }

            call_scheduler_or_handoff(&mut wait_guard, || {
                #[allow(unsafe_code)]
                // SAFETY: Called on a Ruby thread holding the GVL with live
                // `scheduler` and `read_io` VALUEs. `LeaderState::Active(token)`
                // ensures at most one Fiber waits on `read_io` at a time.
                // `call_scheduler_or_handoff` runs `abort_and_handoff` inside
                // `rb_ensure` so cancellation aborts Tokio and hands off cleanly
                // without disturbing `ec->errinfo`.
                unsafe {
                    rb_sys::rb_fiber_scheduler_io_wait_readable(
                        scheduler.as_raw(),
                        read_io.as_raw(),
                    )
                }
            })?;

            // Immediately drain the wake pipe and unblock ready Followers so
            // the pipe is cleared even if this Leader finishes on the next check.
            dispatch_ready_tokens(ruby, &mut wait_guard, &shared, scheduler, blocker)?;
        } else {
            call_scheduler_or_handoff(&mut wait_guard, || {
                #[allow(unsafe_code)]
                // SAFETY: Called on a Ruby thread holding the GVL with live
                // `scheduler` and `blocker` VALUEs. `call_scheduler_or_handoff`
                // traps any Ruby exception or jump tag (`Async::Stop`,
                // `Fiber#raise`, `Timeout`, `Thread#kill`) and runs cleanup
                // inside `rb_ensure`.
                unsafe {
                    rb_sys::rb_fiber_scheduler_block(
                        scheduler.as_raw(),
                        blocker.as_raw(),
                        ruby.qnil().as_raw(),
                    )
                }
            })?;
        }
    }
}

/// Ownership of the single `rb_fiber_scheduler_io_wait_readable(read_io)` slot.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LeaderState {
    /// No Fiber is waiting on `read_io` and no promotion is in flight.
    None,
    /// Follower `token` (still present in `waiters`) has been unblocked to take
    /// over leadership when it resumes.
    Promoted(u64),
    /// Fiber `token` (not in `waiters`) currently owns the `io_wait_readable`
    /// slot.
    Active(u64),
}

/// Per-Ruby-thread O(1) Fiber reactor stored as a hidden ivar on `Thread.current`.
///
/// Managed by Ruby's GC with [`DataTypeFunctions::mark`] so `read_io`,
/// `blocker`, all suspended Follower `Fiber` handles, and any pending
/// `ready_buf` handles stay rooted and pinned across GC cycles without global
/// root leaks or unsafe thread-exit hooks.
struct FiberReactor {
    native: ProcessLocal<ReactorNative>,
    read_io: Opaque<Value>,
    blocker: Opaque<Value>,
    state: RefCell<ReactorState>,
}

#[allow(unsafe_code)]
// SAFETY: `FiberReactor` is `Send`, `data_type` matches its `DataTypeFunctions`
// implementation (`mark` + `size`, without `free_immediately` because Windows
// `Drop` unwraps the CRT fd via `rb_w32_unwrap_io_handle`), and `class` returns
// an anonymous GC-rooted `Class.new(Object)` with its allocator undefined.
unsafe impl TypedData for FiberReactor {
    fn class(ruby: &Ruby) -> RClass {
        ruby.get_inner(&REACTOR_CLASS)
    }

    fn data_type() -> &'static DataType {
        static DATA_TYPE: DataType = DataType::builder::<FiberReactor>(c"wreq_fiber_reactor")
            .mark()
            .size()
            .build();
        &DATA_TYPE
    }
}

impl DataTypeFunctions for FiberReactor {
    fn mark(&self, marker: &gc::Marker) {
        marker.mark(self.read_io);
        marker.mark(self.blocker);
        if let Ok(state) = self.state.try_borrow() {
            for fiber in state.waiters.values() {
                marker.mark(*fiber);
            }
            for fiber in &state.ready_buf {
                marker.mark(*fiber);
            }
        }
    }
}

/// Native OS resources for [`FiberReactor`], guarded by [`ProcessLocal`] for fork safety.
///
/// Field declaration order defines drop order (first declared = first dropped):
/// 1. `shared` releases the reactor's clone of [`SharedWake`].
/// 2. `_read_fd` unwraps the Windows CRT fd slot without closing the Win32 HANDLE.
/// 3. `_reader` keeps the OS read handle valid until after `_read_fd` unwraps.
struct ReactorNative {
    shared: Arc<SharedWake>,
    _read_fd: ReadFdGuard,
    _reader: Arc<PipeReader>,
}

/// Mutable Ruby-thread state guarded by the GVL.
///
/// Never borrowed across `io_wait`, `block`, or `unblock` callbacks.
struct ReactorState {
    next_token: u64,
    leader: LeaderState,
    /// Suspended Follower Fibers (including at most one `Promoted` Follower,
    /// never the `Active` Leader).
    waiters: HashMap<u64, Opaque<Fiber>>,
    /// Reusable completion token buffer drained from [`SharedWake`].
    completed_buf: Vec<u64>,
    /// Reusable queue of Fibers awaiting `rb_fiber_scheduler_unblock`; stored
    /// inside [`ReactorState`] so every entry remains GC-rooted across `unblock`
    /// callbacks.
    ready_buf: Vec<Opaque<Fiber>>,
}

impl ReactorState {
    /// Trim oversized heap buffers once no waiters remain after a burst spike.
    fn shrink_idle_buffers(&mut self) {
        if self.waiters.capacity() > MAX_IDLE_CAPACITY {
            self.waiters.shrink_to(MAX_IDLE_CAPACITY);
        }
        if self.completed_buf.capacity() > MAX_IDLE_CAPACITY {
            self.completed_buf.shrink_to(MAX_IDLE_CAPACITY);
        }
        if self.ready_buf.capacity() > MAX_IDLE_CAPACITY {
            self.ready_buf.shrink_to(MAX_IDLE_CAPACITY);
        }
    }
}

/// Thread-safe completion queue and coalesced wake pipe shared with Tokio workers.
///
/// Field declaration order ensures `state` (owning [`PipeWriter`]) drops before
/// `reader` (`Arc<PipeReader>`), so the write end can never hit a closed read
/// end (`EPIPE`/`SIGPIPE`).
struct SharedWake {
    state: Mutex<WakeState>,
    reader: Arc<PipeReader>,
}

struct WakeState {
    tokens: Vec<u64>,
    /// True iff `writer.write_all(&[1])` succeeded and the Leader has not yet
    /// read that byte back out. Guarantees `read_exact` never blocks and
    /// coalesces concurrent completions into a single pipe write.
    pipe_armed: bool,
    writer: PipeWriter,
}

impl SharedWake {
    /// Record a completed task token and arm the wake pipe if not already armed.
    fn notify(&self, token: u64) {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        state.tokens.push(token);
        if !state.pipe_armed && state.writer.write_all(&[1]).is_ok() {
            state.pipe_armed = true;
        }
    }

    /// Drain all completed tokens into `out` and clear the wake byte if armed.
    fn drain_tokens(&self, out: &mut Vec<u64>) {
        out.clear();
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        if state.pipe_armed {
            let mut byte = [0u8; 1];
            let _ = (&*self.reader).read_exact(&mut byte);
            state.pipe_armed = false;
        }
        std::mem::swap(&mut state.tokens, out);
    }
}

/// Notify [`SharedWake`] when a spawned Tokio task exits, even if its future
/// panics before sending a result on the `oneshot` channel.
struct NotifyOnDrop {
    shared: Arc<SharedWake>,
    token: u64,
}

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.shared.notify(self.token);
    }
}

/// RAII guard for a single waiting Fiber.
///
/// On cancellation or early error (`armed == true`), aborts the Tokio task. On
/// both normal completion ([`WaitGuard::disarm`]) and unwind (`Drop`), removes
/// any Follower entry and promotes a surviving Follower if this Fiber owned
/// leadership.
struct WaitGuard<'rb> {
    ruby: &'rb Ruby,
    reactor: Obj<FiberReactor>,
    scheduler: Value,
    token: u64,
    abort_handle: Option<AbortHandle>,
    armed: bool,
}

impl WaitGuard<'_> {
    /// Mark the wait complete without aborting the finished Tokio task, then
    /// release registration and hand off leadership if needed.
    fn disarm(&mut self) {
        self.armed = false;
        self.abort_handle = None;
        self.release_and_handoff();
    }

    /// Abort the in-flight Tokio task and complete registration/leadership
    /// cleanup exactly once (called from `rb_ensure` on Ruby unwind or `Drop`).
    fn abort_and_handoff(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        if let Some(handle) = self.abort_handle.take() {
            handle.abort();
        }
        self.release_and_handoff();
    }

    fn release_and_handoff(&self) {
        let held_leadership = self
            .reactor
            .state
            .try_borrow_mut()
            .ok()
            .is_some_and(|mut state| {
                state.waiters.remove(&self.token);
                let is_active = state.leader == LeaderState::Active(self.token);
                let is_promoted = state.leader == LeaderState::Promoted(self.token);
                if is_promoted {
                    // Hold `Active` while draining any residual `ready_buf` so
                    // an eager scheduler cannot re-enter `dispatch_ready_tokens`.
                    state.leader = LeaderState::Active(self.token);
                }
                is_active || is_promoted
            });

        if !held_leadership {
            return;
        }

        let blocker = self.ruby.get_inner(self.reactor.blocker);

        // Drain any completed Followers still queued in `ready_buf` (for
        // example if the Leader unwound mid-`dispatch_ready_tokens`) before
        // relinquishing leadership, so completed Fibers are never stranded.
        loop {
            let next_ready = self
                .reactor
                .state
                .try_borrow_mut()
                .ok()
                .and_then(|mut state| state.ready_buf.pop().map(|f| self.ruby.get_inner(f)));
            let Some(fiber) = next_ready else {
                break;
            };
            let _ = protect(|| {
                #[allow(unsafe_code)]
                // SAFETY: Called on the GVL-holding Ruby thread inside
                // `rb_ensure` (or normal completion / Rust error return) with
                // live `scheduler`, `blocker`, and `fiber` VALUEs while zero
                // `RefCell` borrows are held. Errors are ignored so cleanup
                // never masks completion results or cancellation tags.
                unsafe {
                    rb_sys::rb_fiber_scheduler_unblock(
                        self.scheduler.as_raw(),
                        blocker.as_raw(),
                        fiber.as_raw(),
                    )
                }
            });
        }

        let next_leader = self
            .reactor
            .state
            .try_borrow_mut()
            .ok()
            .and_then(|mut state| {
                if state.leader != LeaderState::Active(self.token) {
                    return None;
                }
                state.leader = LeaderState::None;
                if let Some((&next_token, &next_fiber)) = state.waiters.iter().next() {
                    state.leader = LeaderState::Promoted(next_token);
                    Some((next_token, self.ruby.get_inner(next_fiber)))
                } else {
                    state.shrink_idle_buffers();
                    None
                }
            });

        if let Some((next_token, next_fiber)) = next_leader {
            let res = protect(|| {
                #[allow(unsafe_code)]
                // SAFETY: Called on the GVL-holding Ruby thread with live
                // `scheduler`, `blocker`, and `next_fiber` VALUEs while zero
                // `RefCell` borrows are held. Errors are caught and ignored so
                // handoff never masks a completion result or cancellation error.
                unsafe {
                    rb_sys::rb_fiber_scheduler_unblock(
                        self.scheduler.as_raw(),
                        blocker.as_raw(),
                        next_fiber.as_raw(),
                    )
                }
            });
            if res.is_err()
                && let Ok(mut state) = self.reactor.state.try_borrow_mut()
                && state.leader == LeaderState::Promoted(next_token)
            {
                state.leader = LeaderState::None;
            }
        }
    }
}

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        self.abort_and_handoff();
    }
}

/// Run a Ruby `Fiber::Scheduler` C-API call inside `rb_protect(rb_ensure(...))`.
///
/// Running [`WaitGuard::abort_and_handoff`] inside CRuby's `rb_ensure` callback
/// lets CRuby itself save and restore `ec->errinfo` — including internal
/// non-`Exception` jump payloads for `TAG_FATAL` (`Thread#kill`/`Fiber#kill`),
/// `TAG_THROW`, and `TAG_BREAK` — before any cleanup `unblock` executes.
fn call_scheduler_or_handoff<F>(
    wait_guard: &mut WaitGuard<'_>,
    func: F,
) -> Result<(), magnus::Error>
where
    F: FnOnce() -> rb_sys::VALUE,
{
    struct EnsureCtx<'a, 'rb, F> {
        func: Option<F>,
        wait_guard: &'a mut WaitGuard<'rb>,
        completed: bool,
    }

    /// Invoke the wrapped scheduler C-API call once.
    ///
    /// # Safety
    ///
    /// `arg` must be the address of a stack-pinned `EnsureCtx` that outlives
    /// `rb_ensure` and is not concurrently accessed.
    #[allow(unsafe_code)]
    unsafe extern "C" fn body<F: FnOnce() -> rb_sys::VALUE>(arg: rb_sys::VALUE) -> rb_sys::VALUE {
        // SAFETY: `call_scheduler_or_handoff` passes `&raw mut ctx` and `body`
        // runs strictly before `cleanup`.
        let ctx = unsafe { &mut *(arg as usize as *mut EnsureCtx<'_, '_, F>) };
        let Some(func) = ctx.func.take() else {
            return rb_sys::Qnil as rb_sys::VALUE;
        };
        let ret = func();
        ctx.completed = true;
        ret
    }

    /// Run `abort_and_handoff` when `body` unwound via a Ruby exception or jump.
    ///
    /// # Safety
    ///
    /// `arg` must be the address of the same stack-pinned `EnsureCtx`; `body`
    /// has already returned or longjmped out.
    #[allow(unsafe_code)]
    unsafe extern "C" fn cleanup<F>(arg: rb_sys::VALUE) -> rb_sys::VALUE {
        // SAFETY: `body` is no longer active, so exclusive access to `ctx` holds.
        // `abort_and_handoff` traps Ruby errors with `protect` and does not panic.
        let ctx = unsafe { &mut *(arg as usize as *mut EnsureCtx<'_, '_, F>) };
        if !ctx.completed {
            ctx.wait_guard.abort_and_handoff();
        }
        rb_sys::Qnil as rb_sys::VALUE
    }

    let mut ctx = EnsureCtx {
        func: Some(func),
        wait_guard,
        completed: false,
    };
    let arg = (&raw mut ctx) as usize as rb_sys::VALUE;

    protect(|| {
        #[allow(unsafe_code)]
        // SAFETY: Called on a Ruby thread holding the GVL while `ctx` stays
        // pinned on this stack frame for the duration of `rb_ensure`.
        unsafe {
            rb_sys::rb_ensure(Some(body::<F>), arg, Some(cleanup::<F>), arg)
        }
    })
    .map(|_| ())
}

/// Transition a woken Follower into [`LeaderState::Active`] if leadership is
/// vacant or specifically promoted to `token`.
fn try_assume_leadership(
    ruby: &Ruby,
    reactor: Obj<FiberReactor>,
    token: u64,
) -> Result<bool, magnus::Error> {
    let mut state = reactor
        .state
        .try_borrow_mut()
        .map_err(|_| memory_error(ruby))?;
    match state.leader {
        LeaderState::None => {
            state.waiters.remove(&token);
            state.leader = LeaderState::Active(token);
            Ok(true)
        }
        LeaderState::Promoted(t) if t == token => {
            state.waiters.remove(&token);
            state.leader = LeaderState::Active(token);
            Ok(true)
        }
        LeaderState::Active(t) if t == token => Ok(true),
        LeaderState::Promoted(_) | LeaderState::Active(_) => Ok(false),
    }
}

/// Drain the shared wake pipe and unblock every completed Follower Fiber.
///
/// Must only be called by the [`LeaderState::Active`] Fiber. Remaining ready
/// Fibers stay inside `state.ready_buf` across each `unblock` call so Ruby GC
/// continues marking them even if `scheduler.unblock` triggers GC.
fn dispatch_ready_tokens(
    ruby: &Ruby,
    wait_guard: &mut WaitGuard<'_>,
    shared: &SharedWake,
    scheduler: Value,
    blocker: Value,
) -> Result<(), magnus::Error> {
    let reactor = wait_guard.reactor;
    let has_ready = {
        let mut state = reactor
            .state
            .try_borrow_mut()
            .map_err(|_| memory_error(ruby))?;
        let state = &mut *state;
        shared.drain_tokens(&mut state.completed_buf);
        if state.completed_buf.is_empty() || state.waiters.is_empty() {
            state.completed_buf.clear();
            !state.ready_buf.is_empty()
        } else {
            let start = state.ready_buf.len();
            for token in state.completed_buf.drain(..) {
                if let Some(fiber) = state.waiters.remove(&token) {
                    state.ready_buf.push(fiber);
                }
            }
            // Reverse the newly appended slice so `pop()` unblocks in FIFO
            // completion order without O(n) front removals.
            if state.ready_buf.len() - start > 1 {
                state.ready_buf[start..].reverse();
            }
            !state.ready_buf.is_empty()
        }
    };

    if !has_ready {
        return Ok(());
    }

    loop {
        let next_fiber = {
            let mut state = reactor
                .state
                .try_borrow_mut()
                .map_err(|_| memory_error(ruby))?;
            state.ready_buf.pop().map(|fiber| ruby.get_inner(fiber))
        };
        let Some(fiber) = next_fiber else {
            return Ok(());
        };
        call_scheduler_or_handoff(wait_guard, || {
            #[allow(unsafe_code)]
            // SAFETY: Called on the GVL-holding Ruby thread with live
            // `scheduler`, `blocker`, and `fiber` VALUEs while zero `RefCell`
            // borrows are held. Any remaining ready Fibers stay rooted in
            // `state.ready_buf` via `FiberReactor::mark` and are drained by
            // `abort_and_handoff` if `unblock` unwinds.
            unsafe {
                rb_sys::rb_fiber_scheduler_unblock(
                    scheduler.as_raw(),
                    blocker.as_raw(),
                    fiber.as_raw(),
                )
            }
        })?;
    }
}

/// Fetch or lazily create the current Ruby thread's [`FiberReactor`].
fn get_or_init_reactor(ruby: &Ruby) -> Result<Obj<FiberReactor>, magnus::Error> {
    let thread = ruby.thread_current();
    let existing: Value = thread.ivar_get(*REACTOR_IVAR)?;
    if !existing.is_nil() {
        return Obj::<FiberReactor>::try_convert(existing);
    }

    let (reader, writer) = io::pipe().map_err(|err| fiber_wake_pipe_error(ruby, &err))?;
    let reader = Arc::new(reader);
    let read_fd = ReadFdGuard::new(ruby, &reader)?;
    let read_io = open_non_owning_io(ruby, read_fd.as_raw_fd())?;
    let blocker = ruby.class_object().new_instance(())?;

    let shared = Arc::new(SharedWake {
        state: Mutex::new(WakeState {
            tokens: Vec::new(),
            pipe_armed: false,
            writer,
        }),
        reader: reader.clone(),
    });

    let reactor = ruby.obj_wrap(FiberReactor {
        native: ProcessLocal::new(ReactorNative {
            shared,
            _read_fd: read_fd,
            _reader: reader,
        }),
        read_io: Opaque::from(read_io),
        blocker: Opaque::from(blocker),
        state: RefCell::new(ReactorState {
            next_token: 1,
            leader: LeaderState::None,
            waiters: HashMap::new(),
            completed_buf: Vec::new(),
            ready_buf: Vec::new(),
        }),
    });

    thread.ivar_set(*REACTOR_IVAR, reactor)?;
    Ok(reactor)
}

/// Wrap an OS file descriptor in a Ruby `IO` without transferring close ownership.
fn open_non_owning_io(ruby: &Ruby, fd: i32) -> Result<Value, magnus::Error> {
    let opts = ruby.hash_new_capa(1);
    opts.aset(ruby.to_symbol("autoclose"), false)?;
    ruby.class_io().funcall("for_fd", (fd, KwArgs(opts)))
}

/// Platform guard exposing a Ruby-compatible CRT file descriptor for `PipeReader`
/// without taking ownership of the underlying OS handle.
#[cfg(unix)]
struct ReadFdGuard {
    fd: i32,
}

#[cfg(unix)]
impl ReadFdGuard {
    fn new(_ruby: &Ruby, reader: &Arc<PipeReader>) -> Result<Self, magnus::Error> {
        use std::os::fd::AsRawFd as _;
        Ok(Self {
            fd: reader.as_raw_fd(),
        })
    }

    #[inline]
    fn as_raw_fd(&self) -> i32 {
        self.fd
    }
}

#[cfg(windows)]
struct ReadFdGuard {
    fd: i32,
}

#[cfg(windows)]
impl ReadFdGuard {
    /// UCRT `_O_RDONLY | _O_BINARY` flags for wrapping a binary pipe handle.
    const O_RDONLY_BINARY: i32 = 0x8000;

    fn new(ruby: &Ruby, reader: &Arc<PipeReader>) -> Result<Self, magnus::Error> {
        use std::os::windows::io::AsRawHandle as _;

        #[allow(unsafe_code)]
        // SAFETY: Called on a Ruby thread holding the GVL. `reader` owns a live
        // Win32 pipe HANDLE that outlives this guard in `ReactorNative`. `Drop`
        // dissociates the CRT fd via `rb_w32_unwrap_io_handle` without closing
        // the OS HANDLE.
        let fd = unsafe {
            rb_sys::rb_w32_wrap_io_handle(reader.as_raw_handle().cast(), Self::O_RDONLY_BINARY)
        };
        if fd < 0 {
            return Err(fiber_wake_pipe_error(ruby, &io::Error::last_os_error()));
        }
        Ok(Self { fd })
    }

    #[inline]
    fn as_raw_fd(&self) -> i32 {
        self.fd
    }
}

#[cfg(windows)]
impl Drop for ReadFdGuard {
    fn drop(&mut self) {
        #[allow(unsafe_code)]
        // SAFETY: `self.fd` was returned by `rb_w32_wrap_io_handle` in this
        // process (`ReactorNative` is `ProcessLocal`) and `read_io` was opened
        // with `autoclose: false`. Unwrapping frees the CRT fd slot while
        // leaving the Win32 HANDLE owned by `ReactorNative::_reader`.
        unsafe {
            let _ = rb_sys::rb_w32_unwrap_io_handle(self.fd);
        }
    }
}
