//! Thread-mode Ruby GVL release and UBF cancellation backend.
//!
//! Releases Ruby's GVL via `rb_thread_call_without_gvl` so other Ruby threads
//! can run in parallel while a Tokio future or short native call executes.
//! Ruby's unblock function (UBF) signals [`CancelFlag`] without invoking any
//! Ruby API; after reacquiring the GVL, wreq-owned cancellations map to
//! `Wreq::InterruptError`.

use std::{
    ffi::c_void,
    future::poll_fn,
    mem::MaybeUninit,
    pin::pin,
    ptr::null_mut,
    sync::atomic::{AtomicBool, Ordering},
    task::Poll,
};

use magnus::Ruby;
use rb_sys::rb_thread_call_without_gvl;
use tokio::{runtime::Runtime as TokioRuntime, sync::Notify};

use crate::error::interrupt_error;

/// Container for safely passing a closure and its result through a C callback.
struct Args<F, R> {
    func: Option<F>,
    result: MaybeUninit<R>,
}

/// Stack-allocated cancellation flag shared between a no-GVL callback and Ruby's UBF.
///
/// No heap allocation is required per no-GVL call: `nogvl_cancellable` keeps the
/// flag on the calling thread's stack for the entire duration of
/// `rb_thread_call_without_gvl` and only exposes shared `&CancelFlag` references
/// to both the callback and Ruby's unblock function.
struct CancelFlag {
    cancelled: AtomicBool,
    notify: Notify,
}

impl CancelFlag {
    /// Create an unsignaled cancellation flag.
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    /// Signal cancellation from Ruby's unblock function without calling Ruby APIs.
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        // `notify_one` stores a permit when no waiter is registered yet, so a
        // signal arriving before `notified().await` cannot be missed.
        self.notify.notify_one();
    }

    /// Poll `future` to completion while observing Ruby thread interruption.
    ///
    /// Checks the atomic flag and polls `future` before registering a `Notify`
    /// waiter, avoiding `Notify` mutex locking and `Waker` cloning whenever
    /// `future` completes on its first poll (such as already-buffered response
    /// frames or non-full body channels).
    async fn run<F: Future>(&self, future: F) -> Option<F::Output> {
        let mut future = pin!(future);
        let mut notified = pin!(self.notify.notified());

        poll_fn(|cx| {
            if self.cancelled.load(Ordering::Acquire) {
                return Poll::Ready(None);
            }
            if let Poll::Ready(output) = future.as_mut().poll(cx) {
                return Poll::Ready(Some(output));
            }
            if notified.as_mut().poll(cx).is_ready() {
                return Poll::Ready(None);
            }
            Poll::Pending
        })
        .await
    }
}

/// Trampoline invoked by `rb_thread_call_without_gvl` for [`nogvl`].
///
/// # Safety
///
/// `arg` must be a valid, uniquely accessible pointer to an initialized
/// `Args<F, R>` that remains alive until this callback returns. `func` must not
/// call Ruby APIs or unwind across the C ABI boundary.
#[allow(unsafe_code)]
unsafe extern "C" fn call_without_gvl<F, R>(arg: *mut c_void) -> *mut c_void
where
    F: FnOnce() -> R,
    R: Sized,
{
    // SAFETY: `nogvl` passes `&raw mut args` on the calling thread's stack and
    // does not access `args` again until `rb_thread_call_without_gvl` returns.
    let args = unsafe { &mut *arg.cast::<Args<F, R>>() };

    if let Some(func) = args.func.take() {
        args.result.write(func());
    }

    null_mut()
}

/// Ruby unblock function (UBF) invoked from another thread to cancel an in-flight wait.
///
/// # Safety
///
/// When non-null, `arg` must point to a valid [`CancelFlag`] that remains alive
/// for the entire duration of `rb_thread_call_without_gvl` and is only accessed
/// via shared references.
#[allow(unsafe_code)]
unsafe extern "C" fn unblock_func(arg: *mut c_void) {
    if !arg.is_null() {
        // SAFETY: `nogvl_cancellable` passes `&raw const flag` from a stack slot
        // that outlives `rb_thread_call_without_gvl`, and `CancelFlag` is `Sync`.
        let flag = unsafe { &*arg.cast::<CancelFlag>() };
        flag.cancel();
    }
}

/// Execute `func` without holding Ruby's GVL.
///
/// WARNING: Do NOT nest calls to [`nogvl`] or [`block_on_with`] inside each
/// other; reacquiring the GVL inside an already-released region deadlocks.
pub(super) fn nogvl<F, R>(func: F) -> R
where
    F: FnOnce() -> R,
    R: Sized,
{
    let mut args = Args {
        func: Some(func),
        result: MaybeUninit::uninit(),
    };

    let arg_ptr = (&raw mut args).cast::<c_void>();

    #[allow(unsafe_code)]
    // SAFETY: Called on a Ruby thread holding the GVL without nested `nogvl`.
    // `args` remains pinned at its stack address until `rb_thread_call_without_gvl`
    // returns. If Ruby raises a pre-call interrupt it longjmps before returning;
    // otherwise `call_without_gvl` ran exactly once and initialized `args.result`.
    unsafe {
        rb_thread_call_without_gvl(Some(call_without_gvl::<F, R>), arg_ptr, None, null_mut());
        args.result.assume_init()
    }
}

/// Build `make_future` off the GVL and drive it to completion on `runtime`
/// with Ruby UBF cancellation support.
///
/// # Errors
///
/// Returns `Wreq::InterruptError` when wreq's native cancellation finishes
/// without a pending Ruby exception or fatal thread-kill event.
pub(super) fn block_on_with<F, Fut>(
    ruby: &Ruby,
    runtime: &TokioRuntime,
    make_future: F,
) -> Result<Fut::Output, magnus::Error>
where
    F: FnOnce() -> Fut,
    Fut: Future,
{
    let result = nogvl_cancellable(|flag| {
        let future = {
            let _enter = runtime.enter();
            make_future()
        };
        runtime.block_on(flag.run(future))
    });

    result.ok_or_else(|| interrupt_error(ruby))
}

/// Execute `func` without the GVL, providing a stack-allocated [`CancelFlag`]
/// wired to Ruby's unblock function.
fn nogvl_cancellable<F, R>(func: F) -> R
where
    F: FnOnce(&CancelFlag) -> R,
    R: Sized,
{
    let flag = CancelFlag::new();

    struct Wrapper<'a, F, R> {
        func: Option<F>,
        flag: &'a CancelFlag,
        result: MaybeUninit<R>,
    }

    let mut wrapper = Wrapper {
        func: Some(func),
        flag: &flag,
        result: MaybeUninit::uninit(),
    };

    /// Trampoline invoked by `rb_thread_call_without_gvl` for [`nogvl_cancellable`].
    ///
    /// # Safety
    ///
    /// `arg` must be a valid, uniquely accessible pointer to `Wrapper<F, R>`
    /// whose `flag` reference remains alive until this callback returns. `func`
    /// must not call Ruby APIs or unwind across the C ABI boundary.
    #[allow(unsafe_code)]
    unsafe extern "C" fn call_with_flag<F, R>(arg: *mut c_void) -> *mut c_void
    where
        F: FnOnce(&CancelFlag) -> R,
    {
        // SAFETY: `nogvl_cancellable` passes `&raw mut wrapper` on the calling
        // thread's stack and does not touch `wrapper` until the FFI call returns.
        let wrapper = unsafe { &mut *arg.cast::<Wrapper<'_, F, R>>() };
        if let Some(func) = wrapper.func.take() {
            wrapper.result.write(func(wrapper.flag));
        }
        null_mut()
    }

    let wrapper_ptr = (&raw mut wrapper).cast::<c_void>();
    let flag_ptr = (&raw const flag).cast_mut().cast::<c_void>();

    #[allow(unsafe_code)]
    // SAFETY: Called on a Ruby thread holding the GVL without nested `nogvl`.
    // Both `flag` and `wrapper` stay at fixed stack addresses for the full call,
    // and Ruby clears the UBF before `rb_thread_call_without_gvl` returns so
    // `unblock_func` cannot dereference `flag_ptr` afterward. `flag` is only ever
    // accessed via shared `&CancelFlag` references (`CancelFlag: Sync`). If
    // `rb_thread_call_without_gvl` returns normally, `call_with_flag` initialized
    // `wrapper.result`.
    unsafe {
        rb_thread_call_without_gvl(
            Some(call_with_flag::<F, R>),
            wrapper_ptr,
            Some(unblock_func),
            flag_ptr,
        );
        wrapper.result.assume_init()
    }
}
