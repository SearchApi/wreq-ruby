//! Unified Tokio runtime ownership and Ruby execution bridge.
//!
//! Callers use [`RuntimeHandle`], [`block_on`], and [`nogvl`] without knowing
//! whether the calling Ruby code is running on a regular OS thread (releasing
//! the GVL in [`gvl`]) or inside a non-blocking Fiber with an active
//! `Fiber::Scheduler` (suspending the Fiber via [`fiber`]).

mod fiber;
mod gvl;

use std::{io, sync::OnceLock};

use magnus::{Ruby, Value};
use tokio::runtime::{Builder, Runtime as TokioRuntime};

use crate::error::runtime_initialization_error;

#[cfg(unix)]
use crate::{
    arch,
    error::{fork_error, fork_handler_error},
};

/// Initialize the global runtime lazily and preserve failures for Ruby.
static RUNTIME: OnceLock<Result<TokioRuntime, io::Error>> = OnceLock::new();

/// Execution backend selected dynamically for the current Ruby calling context.
enum ExecutionContext {
    /// Non-blocking Fiber driven by an active `Fiber::Scheduler`.
    Fiber(Value),
    /// Regular Ruby thread or blocking Fiber using `rb_thread_call_without_gvl`.
    Thread,
}

impl ExecutionContext {
    /// Detect whether the current Ruby call should yield to a `Fiber::Scheduler`
    /// or release the GVL on the calling OS thread.
    #[inline]
    fn current(ruby: &Ruby) -> Self {
        match fiber::current_scheduler(ruby) {
            Some(scheduler) => Self::Fiber(scheduler),
            None => Self::Thread,
        }
    }

    /// Drive `make_future` on `runtime` using the selected Ruby backend.
    fn block_on_with<F, Fut>(
        self,
        ruby: &Ruby,
        runtime: &TokioRuntime,
        make_future: F,
    ) -> Result<Fut::Output, magnus::Error>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future + Send + 'static,
        Fut::Output: Send + 'static,
    {
        match self {
            Self::Fiber(scheduler) => fiber::block_on_with(ruby, runtime, scheduler, make_future),
            Self::Thread => gvl::block_on_with(ruby, runtime, make_future),
        }
    }
}

/// Handle selecting the Tokio runtime used by a client or response.
///
/// Currently always resolves to the lazily initialized process-wide default
/// runtime, preserving prefork safety and default worker sizing while providing
/// a single seam for future custom runtime support.
#[derive(Clone)]
pub(crate) enum RuntimeHandle {
    /// Lazily initialized process-wide Tokio runtime.
    Default,
}

impl RuntimeHandle {
    /// Resolve the underlying Tokio runtime after checking process ownership.
    fn resolve(&self, ruby: &Ruby) -> Result<&TokioRuntime, magnus::Error> {
        match self {
            Self::Default => default_runtime(ruby),
        }
    }

    /// Drive a future to completion on this runtime without blocking Ruby.
    ///
    /// Automatically dispatches to the active `Fiber::Scheduler` inside a
    /// non-blocking Fiber or releases Ruby's GVL with UBF cancellation on a
    /// regular thread.
    ///
    /// The future must not construct Ruby objects or Ruby exceptions. Its
    /// output is returned unchanged after returning to the Ruby thread.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` if the runtime belongs to a parent process,
    /// `Wreq::BuilderError` if the Tokio runtime cannot be initialized,
    /// `Wreq::InterruptError` if Ruby interrupts a thread wait, or the
    /// original Ruby exception/jump if a Fiber wait is cancelled.
    pub(crate) fn block_on<F>(&self, ruby: &Ruby, future: F) -> Result<F::Output, magnus::Error>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.block_on_with(ruby, move || future)
    }

    /// Build a future off the GVL (or on a Tokio worker in Fiber mode) and
    /// drive it to completion on this runtime.
    ///
    /// Keeping synchronous setup (such as request building and serialization)
    /// inside `make_future` avoids bloating the async state machine while still
    /// running CPU work without holding Ruby's GVL.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` if the runtime belongs to a parent process,
    /// `Wreq::BuilderError` if the Tokio runtime cannot be initialized,
    /// `Wreq::InterruptError` if Ruby interrupts a thread wait, or the
    /// original Ruby exception/jump if a Fiber wait is cancelled.
    pub(crate) fn block_on_with<F, Fut>(
        &self,
        ruby: &Ruby,
        make_future: F,
    ) -> Result<Fut::Output, magnus::Error>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future + Send + 'static,
        Fut::Output: Send + 'static,
    {
        let runtime = self.resolve(ruby)?;
        ExecutionContext::current(ruby).block_on_with(ruby, runtime, make_future)
    }
}

/// Reject a child process that inherited an initialized native runtime.
///
/// # Errors
///
/// Returns `Wreq::ForkError` when the global runtime belongs to the parent
/// process.
pub(crate) fn ensure_runtime_owner(ruby: &Ruby) -> Result<(), magnus::Error> {
    #[cfg(unix)]
    if let Some((owner_pid, current_pid)) = arch::forked_process_ids() {
        return Err(fork_error(ruby, owner_pid, current_pid));
    }

    #[cfg(not(unix))]
    let _ = ruby;

    Ok(())
}

/// Resolve or lazily initialize the process-wide default Tokio runtime.
fn default_runtime(ruby: &Ruby) -> Result<&'static TokioRuntime, magnus::Error> {
    // Install fork tracking at the same point as the lazy runtime. Loading the
    // extension alone must not claim the runtime for the parent process.
    #[cfg(unix)]
    arch::initialize_fork_tracking().map_err(|err| fork_handler_error(ruby, &err))?;

    ensure_runtime_owner(ruby)?;
    RUNTIME
        .get_or_init(|| {
            let mut builder = Builder::new_multi_thread();
            builder.enable_all().build()
        })
        .as_ref()
        .map_err(|err| runtime_initialization_error(ruby, err))
}

/// Drive a future to completion on the current process's default Tokio runtime.
///
/// # Errors
///
/// Returns `Wreq::ForkError` if the runtime belongs to a parent process,
/// `Wreq::BuilderError` if the Tokio runtime cannot be initialized,
/// `Wreq::InterruptError` if Ruby interrupts a thread wait, or the original
/// Ruby exception/jump if a Fiber wait is cancelled.
pub(crate) fn block_on<F>(ruby: &Ruby, future: F) -> Result<F::Output, magnus::Error>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    RuntimeHandle::Default.block_on(ruby, future)
}

/// Run synchronous non-Ruby work without holding Ruby's GVL.
///
/// Used for short native operations that do not await Tokio futures (such as
/// building a client or dropping a detached stream). Must not be nested or
/// invoke Ruby APIs.
#[inline]
pub(crate) fn nogvl<F, R>(func: F) -> R
where
    F: FnOnce() -> R,
    R: Sized,
{
    gvl::nogvl(func)
}
