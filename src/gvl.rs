//! FFI helpers for releasing Ruby's GVL with interrupt cancellation support.

use std::{
    ffi::c_void,
    future::poll_fn,
    mem,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::pin,
    ptr::{from_ref, null_mut},
    sync::atomic::{AtomicBool, Ordering},
    task::Poll,
};

use magnus::{
    Error, Ruby,
    rb_sys::{AsRawValue, protect},
};
use rb_sys::rb_thread_call_without_gvl;
use tokio::sync::Notify;

use crate::arch::ProcessLocal;

/// The callback takes the closure before producing an outcome, so large
/// request captures and responses can share one stack slot across Ruby jumps.
enum Args<F, R> {
    Pending(Option<F>),
    Completed(Option<std::thread::Result<R>>),
}

impl<F, R> Args<F, R> {
    /// Empty the slot in its owner after Ruby's interrupt checks. Taking only
    /// the active field avoids moving a large request capture with a small result.
    ///
    /// # Errors
    ///
    /// Returns `RuntimeError` if the callback panicked or never ran.
    fn take_result(&mut self, ruby: &Ruby) -> Result<R, Error> {
        if let Self::Completed(outcome) = self
            && let Some(result) = outcome.take()
        {
            return result.map_err(|_| {
                Error::new(
                    ruby.exception_runtime_error(),
                    "native no-GVL operation panicked",
                )
            });
        }
        if let Self::Pending(work) = self {
            drop(work.take());
        }
        Err(Error::new(
            ruby.exception_runtime_error(),
            "no-GVL callback did not run",
        ))
    }
}

/// Stack-allocated cancellation flag shared between a no-GVL callback and Ruby's UBF.
///
/// No heap allocation is required per no-GVL call: `nogvl_cancellable` keeps the
/// flag on the calling thread's stack for the entire duration of
/// `rb_thread_call_without_gvl` and only exposes shared `&CancelFlag` references
/// to both the callback and Ruby's unblock function.
pub struct CancelFlag {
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

    /// Build the future unless already cancelled, then poll it while observing cancellation.
    ///
    /// Checks the atomic flag and polls `future` before registering a `Notify`
    /// waiter, avoiding `Notify` mutex locking and `Waker` cloning whenever
    /// `future` completes on its first poll (such as already-buffered response
    /// frames or non-full body channels).
    pub fn run<F: Future>(
        &self,
        make_future: impl FnOnce() -> F,
    ) -> impl Future<Output = Option<F::Output>> {
        let future = (!self.cancelled.load(Ordering::Acquire)).then(make_future);
        async move {
            let mut future = pin!(future?);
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
}

/// Trampoline invoked by `rb_thread_call_without_gvl`.
///
/// # Safety
///
/// `arg` must be a valid, uniquely accessible pointer to an initialized
/// `ProcessLocal<Args<F, R>>` that remains alive until this callback returns.
/// The closure and its destructors must not access Ruby without the GVL.
#[allow(unsafe_code)]
unsafe extern "C" fn call_without_gvl<F, R>(arg: *mut c_void) -> *mut c_void
where
    F: FnOnce() -> R + Send,
    R: Send,
{
    // SAFETY: `run_without_gvl` passes an initialized stack slot exclusively
    // to this callback for the duration of the synchronous native call.
    let slot = unsafe { &mut *arg.cast::<ProcessLocal<Args<F, R>>>() };

    if let Some(args) = slot.get_mut_if_owned()
        && let Args::Pending(work) = args
    {
        // Taking the closure inside catch_unwind keeps large captures out of
        // its temporary storage. Save the panic payload for the owning caller.
        let outcome = catch_unwind(AssertUnwindSafe(|| work.take().map(|func| func())));
        *args = Args::Completed(outcome.transpose());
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
        // SAFETY: The pointer comes from a shared reference to the caller's
        // stack flag, which outlives the registered UBF. `CancelFlag` is `Sync`.
        let flag = unsafe { &*arg.cast::<CancelFlag>() };
        flag.cancel();
    }
}

/// Runs native work on the calling Ruby thread with the GVL released.
///
/// The caller must hold the GVL. `Send` rejects thread-bound Ruby handles in
/// captures and results. The closure must still avoid Ruby APIs and nested
/// no-GVL calls. It may borrow native data for the duration of this call.
///
/// # Errors
///
/// Propagates Ruby exceptions and non-local jumps from either interrupt check.
/// Returns `Wreq::ForkError` if a signal handler forks and returns in the child.
/// An unwinding panic in native work becomes `RuntimeError` once the GVL is held.
pub fn nogvl<F, R>(ruby: &Ruby, func: F) -> Result<R, Error>
where
    F: FnOnce() -> R + Send,
    R: Send,
{
    run_without_gvl(ruby, func, None)
}

/// Runs native work as in [`nogvl`], with a flag signaled by Ruby's unblock function.
///
/// # Errors
///
/// A Ruby exception or non-local jump takes precedence over the callback's
/// result, including a caught panic, cancellation or process ownership error.
pub fn nogvl_cancellable<F, R>(ruby: &Ruby, func: F) -> Result<R, Error>
where
    F: FnOnce(&CancelFlag) -> R + Send,
    R: Send,
{
    let flag = CancelFlag::new();
    run_without_gvl(ruby, || func(&flag), Some(&flag))
}

/// Keeps the callback and its output on the caller's side of Ruby's interrupt checks.
///
/// # Errors
///
/// Preserves Ruby's exception or jump. A child cannot run a parent's callback,
/// take its result, or destroy either on an interrupt.
fn run_without_gvl<F, R>(ruby: &Ruby, func: F, flag: Option<&CancelFlag>) -> Result<R, Error>
where
    F: FnOnce() -> R + Send,
    R: Send,
{
    let mut args = ProcessLocal::new(Args::Pending(Some(func)));
    let args_ptr = (&raw mut args).cast();
    let (unblock, flag_ptr) = match flag {
        Some(flag) => (
            Some(unblock_func as unsafe extern "C" fn(*mut c_void)),
            from_ref(flag).cast_mut().cast(),
        ),
        None => (None, null_mut()),
    };

    protect(|| {
        #[allow(unsafe_code)]
        // SAFETY: The Ruby caller holds the GVL. Only the synchronous callback
        // accesses the stack slot at `args_ptr`. Ruby unregisters the UBF
        // before checking interrupts on return, so its shared `CancelFlag`
        // stays live for every invocation. On a jump to `protect`, the outer
        // frame still owns the uncalled closure, output or panic payload.
        unsafe {
            rb_thread_call_without_gvl(Some(call_without_gvl::<F, R>), args_ptr, unblock, flag_ptr);
        }
        ruby.qnil().as_raw()
    })?;
    let result = args.get_mut(ruby)?.take_result(ruby);
    // Only the empty slot remains. Its Drop would check the same owner again.
    // Ruby jumps above still leave cleanup to ProcessLocal.
    mem::forget(args);
    result
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        ptr::null_mut,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        time::Duration,
    };

    use magnus::{Error, Ruby, Thread, Value, exception::ExceptionClass, prelude::*};
    use rb_sys::rb_thread_call_without_gvl2;

    use super::{Args, CancelFlag, call_without_gvl, nogvl, nogvl_cancellable};
    use crate::{arch::ProcessLocal, client::response::Response, rt::RuntimeHandle};

    #[test]
    fn cancellation_before_or_during_setup_skips_unstarted_work() {
        use futures_util::FutureExt;

        for cancel_before in [true, false] {
            let flag = CancelFlag::new();
            if cancel_before {
                flag.cancel();
            }
            let mut built = false;
            let mut polled = false;
            let work = flag.run(|| {
                built = true;
                flag.cancel();
                async { polled = true }
            });

            assert_eq!(work.now_or_never(), Some(None));
            assert_eq!(built, !cancel_before);
            assert!(!polled);
        }
    }

    fn run<R: Send>(
        ruby: &Ruby,
        cancellable: bool,
        func: impl FnOnce() -> R + Send,
    ) -> Result<R, Error> {
        if cancellable {
            nogvl_cancellable(ruby, |_| func())
        } else {
            nogvl(ruby, func)
        }
    }

    // Queue an interrupt for the next no-GVL call without delivering it on return.
    pub(crate) fn queue_for_next_call<F: FnOnce() + Send>(
        ruby: &Ruby,
        wait: F,
    ) -> Result<(), Error> {
        let mut args = ProcessLocal::new(Args::Pending(Some(wait)));
        // gvl2 may skip the callback when an unrelated interrupt is already pending.
        while matches!(args.get(ruby)?, Args::Pending(_)) {
            ruby.thread_check_ints()?;
            #[allow(unsafe_code)]
            // SAFETY: The calling Ruby thread holds the GVL. Only the synchronous
            // callback borrows this initialized stack slot. The supplied work
            // does not call Ruby and the callback catches unwinding panics.
            unsafe {
                rb_thread_call_without_gvl2(
                    Some(call_without_gvl::<F, ()>),
                    (&raw mut args).cast(),
                    None,
                    null_mut(),
                );
            }
        }
        args.get_mut(ruby)?.take_result(ruby)
    }

    #[derive(Debug)]
    enum InterruptAt {
        Entry,
        Return,
    }

    #[cfg(unix)]
    pub(crate) fn signal_caller() {
        #[allow(unsafe_code)]
        // SAFETY: SIGUSR1 has a Ruby-installed handler. POSIX raise targets the
        // calling thread synchronously; no Ruby API or Ruby value is used here.
        let status = unsafe { libc::raise(libc::SIGUSR1) };
        assert_eq!(status, 0);
    }

    #[cfg(unix)]
    fn check_forked_callback_slots(ruby: &Ruby) -> Result<(), Error> {
        let fork_error: ExceptionClass = ruby.eval("Wreq::ForkError")?;
        let owner = std::process::id();
        for at in [InterruptAt::Entry, InterruptAt::Return] {
            let trap = match at {
                InterruptAt::Entry => "Signal.trap(:USR1) { $gvl_child = fork }",
                InterruptAt::Return => {
                    "Signal.trap(:USR1) { $gvl_child = fork; raise Interrupt, 'discard output' unless $gvl_child }"
                }
            };
            ruby.eval::<Value>(trap)?;
            let ran = Arc::new(AtomicBool::new(false));
            let capture = ran.clone();
            let work = move || {
                capture.store(true, Ordering::Relaxed);
                capture
            };
            let result = match at {
                InterruptAt::Entry => {
                    queue_for_next_call(ruby, signal_caller)?;
                    nogvl(ruby, work)
                }
                InterruptAt::Return => nogvl(ruby, || {
                    signal_caller();
                    work()
                }),
            };

            if std::process::id() != owner {
                let rejected = result.is_err_and(|err| match at {
                    InterruptAt::Entry => err.is_kind_of(fork_error),
                    InterruptAt::Return => {
                        err.is_kind_of(ruby.exception_interrupt())
                            && err.to_string() == "discard output"
                    }
                });
                let ran_at_expected_time =
                    ran.load(Ordering::Relaxed) == matches!(at, InterruptAt::Return);
                let kept_reference = Arc::strong_count(&ran) == 2;
                ruby.module_process().funcall::<_, _, Value>(
                    "exit!",
                    (rejected && ran_at_expected_time && kept_reference,),
                )?;
                return Ok(());
            }
            let success: bool = ruby.eval("Process.wait2($gvl_child).last.success?")?;
            assert!(success, "child failed the no-GVL {at:?} check");
            drop(result?);
            assert!(ran.load(Ordering::Relaxed));
            assert_eq!(Arc::strong_count(&ran), 1);
        }
        Ok(())
    }

    // Queue a Ruby interrupt while the main thread is in a specific native callback.
    fn interrupt_during_wait(ruby: &Ruby) -> (Thread, impl FnOnce() + Send + 'static) {
        const TIMEOUT: Duration = Duration::from_secs(10);
        let (started, wait_for_start) = mpsc::channel();
        let (queued, wait_for_interrupt) = mpsc::channel();
        let interrupter = ruby.thread_create_from_fn(move |ruby| {
            nogvl(ruby, move || wait_for_start.recv_timeout(TIMEOUT))?
                .map_err(|err| Error::new(ruby.exception_runtime_error(), err.to_string()))?;
            let raised = ruby.thread_main().funcall::<_, _, Value>(
                "raise",
                (ruby.exception_interrupt(), "interrupt native work"),
            );
            let _ = queued.send(());
            raised
        });

        let wait = move || {
            let _ = started.send(());
            let _ = wait_for_interrupt.recv_timeout(TIMEOUT);
        };
        (interrupter, wait)
    }

    fn check_interrupt(ruby: &Ruby, cancellable: bool, at: InterruptAt) -> Result<(), Error> {
        let (interrupter, wait) = interrupt_during_wait(ruby);
        let ran = Arc::new(AtomicBool::new(false));
        let capture = ran.clone();
        let work = move || {
            capture.store(true, Ordering::Relaxed);
            capture
        };
        let result = match at {
            InterruptAt::Entry => {
                queue_for_next_call(ruby, wait)?;
                run(ruby, cancellable, work)
            }
            InterruptAt::Return => run(ruby, cancellable, || {
                wait();
                work()
            }),
        };
        let _: Value = interrupter.funcall("value", ())?;
        assert_eq!(result.unwrap_err().to_string(), "interrupt native work");
        assert_eq!(
            ran.load(Ordering::Relaxed),
            matches!(at, InterruptAt::Return)
        );
        assert_eq!(Arc::strong_count(&ran), 1);
        Ok(())
    }

    fn check_unstarted_callback(ruby: &Ruby) {
        let probe = Arc::new(());
        let capture = probe.clone();
        let mut args = Args::<_, ()>::Pending(Some(move || drop(capture)));
        let error = args.take_result(ruby).unwrap_err();
        assert_eq!(
            error.to_string(),
            "RuntimeError: no-GVL callback did not run"
        );
        // The wrapper must be free to discard the slot without running its Drop.
        assert_eq!(Arc::strong_count(&probe), 1);
    }

    fn check_native_panic(ruby: &Ruby, cancellable: bool) -> Result<(), Error> {
        let probe = Arc::new(());
        let payload = probe.clone();
        let error =
            run::<()>(ruby, cancellable, move || std::panic::panic_any(payload)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "RuntimeError: native no-GVL operation panicked"
        );
        assert_eq!(Arc::strong_count(&probe), 1);

        let (interrupter, wait) = interrupt_during_wait(ruby);
        let payload = probe.clone();
        let error = run::<()>(ruby, cancellable, move || {
            wait();
            std::panic::panic_any(payload);
        })
        .unwrap_err();
        let _: Value = interrupter.funcall("value", ())?;
        assert!(error.is_kind_of(ruby.exception_interrupt()));
        assert_eq!(error.to_string(), "interrupt native work");
        assert_eq!(Arc::strong_count(&probe), 1);
        Ok(())
    }

    fn check_masked_interrupt(ruby: &Ruby, cancellable: bool) -> Result<(), Error> {
        let work = ruby.proc_from_fn(move |ruby, _, _| {
            let (interrupter, wait) = interrupt_during_wait(ruby);
            let result = run::<()>(ruby, cancellable, || {
                wait();
                panic!("panic with a masked interrupt");
            });
            let _: Value = interrupter.funcall("value", ())?;
            result
        });
        let events: Vec<String> = magnus::eval!(
            ruby,
            r#"
                events = []
                begin
                  Thread.handle_interrupt(Interrupt => :never) do
                    work.call
                  rescue RuntimeError => error
                    events << error.message if Thread.pending_interrupt?(Interrupt)
                  end
                rescue Interrupt => error
                  events << error.message
                end
                events
            "#,
            work
        )?;
        assert_eq!(
            events,
            ["native no-GVL operation panicked", "interrupt native work"]
        );
        Ok(())
    }

    fn check_panicking_body_read(ruby: &Ruby) -> Result<(), Error> {
        let stream = std::iter::once_with(|| -> std::io::Result<&'static str> {
            panic!("panic while polling the response body")
        });
        let body = wreq::Body::wrap_stream(futures_util::stream::iter(stream));
        let response =
            Response::from_stream(http::Response::new(body).into(), RuntimeHandle::Default);
        let error = Response::bytes(ruby, &response).unwrap_err();
        assert_eq!(
            error.to_string(),
            "RuntimeError: native no-GVL operation panicked"
        );

        // The panicked future consumed the detached body, but the metadata and
        // runtime must still work.
        let unavailable: ExceptionClass = ruby.eval("Wreq::MemoryError")?;
        assert!(
            Response::bytes(ruby, &response)
                .unwrap_err()
                .is_kind_of(unavailable)
        );
        assert_eq!(Response::code(ruby, &response)?, 200);
        let next = Response::from_stream(http::Response::new("ok").into(), RuntimeHandle::Default);
        assert_eq!(Response::bytes(ruby, &next)?, "ok");
        Ok(())
    }

    fn check_interrupted_close(ruby: &Ruby, at: InterruptAt) -> Result<(), Error> {
        // Dropping this unread stream runs the handshake inside the close callback.
        struct OnDrop<F: FnOnce()>(Option<F>);
        impl<F: FnOnce()> Drop for OnDrop<F> {
            fn drop(&mut self) {
                if let Some(run) = self.0.take() {
                    run();
                }
            }
        }

        let (interrupter, wait) = interrupt_during_wait(ruby);
        let body = match at {
            InterruptAt::Entry => {
                queue_for_next_call(ruby, wait)?;
                wreq::Body::from("ok")
            }
            InterruptAt::Return => {
                let on_drop = OnDrop(Some(wait));
                wreq::Body::wrap_stream(futures_util::stream::once(async move {
                    drop(on_drop);
                    Ok::<_, std::io::Error>("ok")
                }))
            }
        };
        let response =
            Response::from_stream(http::Response::new(body).into(), RuntimeHandle::Default);
        let err = Response::close(ruby, &response).unwrap_err();
        let _: Value = interrupter.funcall("value", ())?;
        assert!(err.is_kind_of(ruby.exception_interrupt()));
        assert_eq!(err.to_string(), "interrupt native work");
        match at {
            InterruptAt::Entry => assert_eq!(Response::bytes(ruby, &response)?, "ok"),
            InterruptAt::Return => {
                let unavailable: ExceptionClass = ruby.eval("Wreq::MemoryError")?;
                assert!(
                    Response::bytes(ruby, &response)
                        .unwrap_err()
                        .is_kind_of(unavailable)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn ruby_events_at_native_boundaries() {
        Ruby::init(|ruby| {
            crate::init(ruby)?;
            check_unstarted_callback(ruby);
            for cancellable in [false, true] {
                check_native_panic(ruby, cancellable)?;
                check_masked_interrupt(ruby, cancellable)?;
                check_interrupt(ruby, cancellable, InterruptAt::Entry)?;
                check_interrupt(ruby, cancellable, InterruptAt::Return)?;
            }
            check_panicking_body_read(ruby)?;
            crate::client::response::check_repeated_close_rollback(ruby)?;
            check_interrupted_close(ruby, InterruptAt::Entry)?;
            check_interrupted_close(ruby, InterruptAt::Return)?;
            #[cfg(unix)]
            check_forked_callback_slots(ruby)?;
            #[cfg(unix)]
            crate::client::response::check_unstarted_body_read_drop(ruby)?;
            #[cfg(unix)]
            crate::client::request::check_pending_module_upload(ruby)?;
            #[cfg(unix)]
            crate::client::request::check_fork_at_response_return(ruby).unwrap();
            Ok(())
        })
        .unwrap();
    }
}
