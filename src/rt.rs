use std::{io, sync::OnceLock};

use magnus::Ruby;
use tokio::runtime::{Builder, Runtime as TokioRuntime};

use crate::{
    error::{interrupt_error, runtime_initialization_error},
    gvl,
};

#[cfg(unix)]
use crate::{
    arch,
    error::{fork_error, fork_handler_error},
};

/// Initialize the global runtime lazily and preserve failures for Ruby.
static RUNTIME: OnceLock<Result<TokioRuntime, io::Error>> = OnceLock::new();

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

    /// Block on a future to completion on this runtime without holding Ruby's GVL.
    ///
    /// The future runs without Ruby's GVL, so it must not construct Ruby objects or
    /// Ruby exceptions. Its output is returned unchanged. If that output is a
    /// `Result`, convert its error after this function returns and reacquires the
    /// GVL.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` if the runtime belongs to a parent process,
    /// `Wreq::BuilderError` if the Tokio runtime cannot be initialized, or
    /// `Wreq::InterruptError` for native cancellation. A panic while polling
    /// becomes `RuntimeError`. Ruby exceptions and thread termination take precedence.
    pub(crate) fn block_on<F>(&self, ruby: &Ruby, future: F) -> Result<F::Output, magnus::Error>
    where
        F: Future + Send,
        F::Output: Send,
    {
        self.block_on_with(ruby, move || future)
    }

    /// Build a future off the GVL and block on it to completion on this runtime.
    ///
    /// Keeping synchronous setup (such as request building and serialization)
    /// inside `make_future` keeps it off the GVL and out of the async state
    /// machine. Cancellation is checked before setup and again before polling.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` if the runtime belongs to a parent process,
    /// `Wreq::BuilderError` if the Tokio runtime cannot be initialized, or
    /// `Wreq::InterruptError` for native cancellation. A panic during setup or
    /// polling becomes `RuntimeError` after the GVL is reacquired. Ruby exceptions
    /// and thread termination take precedence over the future's outcome.
    pub(crate) fn block_on_with<F, Fut>(
        &self,
        ruby: &Ruby,
        make_future: F,
    ) -> Result<Fut::Output, magnus::Error>
    where
        F: FnOnce() -> Fut + Send,
        Fut: Future + Send,
        Fut::Output: Send,
    {
        let runtime = self.resolve(ruby)?;
        let result = gvl::nogvl_cancellable(ruby, |flag| {
            let future = flag.run(|| {
                let _enter = runtime.enter();
                make_future()
            });
            runtime.block_on(future)
        })?;

        result.ok_or_else(|| interrupt_error(ruby))
    }
}

/// Reject a child process that inherited an initialized native runtime.
///
/// # Errors
///
/// Returns `Wreq::ForkError` if this process inherited an initialized runtime.
#[cfg(unix)]
fn ensure_runtime_owner(ruby: &Ruby) -> Result<(), magnus::Error> {
    if let Some((owner_pid, current_pid)) = arch::forked_process_ids() {
        return Err(fork_error(ruby, owner_pid, current_pid));
    }
    Ok(())
}

/// Resolve or lazily initialize the process-wide default Tokio runtime.
fn default_runtime(ruby: &Ruby) -> Result<&'static TokioRuntime, magnus::Error> {
    // Install fork tracking at the same point as the lazy runtime. Loading the
    // extension alone must not claim the runtime for the parent process.
    #[cfg(unix)]
    {
        arch::initialize_fork_tracking().map_err(|err| fork_handler_error(ruby, &err))?;
        ensure_runtime_owner(ruby)?;
    }

    RUNTIME
        .get_or_init(|| {
            let mut builder = Builder::new_multi_thread();
            builder.enable_all().build()
        })
        .as_ref()
        .map_err(|err| runtime_initialization_error(ruby, err))
}

/// Block on a future to completion on the current process's default Tokio runtime.
///
/// Move local handles into the future (e.g. `async move { tx.send(bytes).await }`)
/// so the no-GVL process guard owns them during the wait.
///
/// # Errors
///
/// Returns `Wreq::ForkError` if the runtime belongs to a parent process,
/// `Wreq::BuilderError` if the Tokio runtime cannot be initialized, or
/// `Wreq::InterruptError` for native cancellation. A panic while polling
/// becomes `RuntimeError`. Ruby exceptions and thread termination take precedence.
pub(crate) fn block_on<F>(ruby: &Ruby, future: F) -> Result<F::Output, magnus::Error>
where
    F: Future + Send + 'static,
    F::Output: Send,
{
    RuntimeHandle::Default.block_on(ruby, future)
}
