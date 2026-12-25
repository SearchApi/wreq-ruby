//! Request option parsing, native request construction, and execution.

use std::{net::IpAddr, time::Duration};

use derive_deftly::Deftly;
use educe::Educe;
use futures_util::TryFutureExt;
use http::header;
use magnus::{RHash, RString, Ruby, TryConvert, Value, scan_args::scan_args, typed_data::Obj};
use wreq::Proxy;

use super::{
    Client,
    body::{Body, form::Form, json::Json},
};
use crate::{
    arch::{ProcessLocal, SUPPORTS_INTERFACE},
    args::{self, derive_deftly_template_RubyArgs},
    client::{query::Query, response::Response},
    cookie::Cookies,
    emulate::Emulation,
    error::wreq_error,
    header::{Headers, OrigHeaders},
    http::{Method, Version},
    rt::RuntimeHandle,
};

/// A parsed Ruby HTTP request ready to resolve a client and execute.
///
/// Holds `(method, url)` plus an optional non-empty options Hash so 0-kwarg
/// requests skip [`Builder`] construction completely, while module-level
/// requests still validate options before building a default client.
pub(crate) struct Request {
    method: Method,
    url: String,
    options: Option<RHash>,
}

impl Request {
    /// Parse `(url, **options)` for a fixed HTTP method.
    ///
    /// # Errors
    ///
    /// Returns `ArgumentError` for invalid arity or `TypeError` for invalid argument types.
    pub(crate) fn from_url_args(method: Method, args: &[Value]) -> Result<Self, magnus::Error> {
        // Only Ruby's argument scanner can distinguish a positional Hash from keywords.
        if let [url] = args
            && let Some(url) = RString::from_value(*url)
        {
            return Ok(Self {
                method,
                url: url.to_string()?,
                options: None,
            });
        }
        let scanned = scan_args::<(String,), (), (), (), RHash, ()>(args)?;
        Ok(Self {
            method,
            url: scanned.required.0,
            options: non_empty_hash(scanned.keywords),
        })
    }

    /// Parse `(method, url, **options)` for dynamic-method requests.
    ///
    /// # Errors
    ///
    /// Returns `ArgumentError` for invalid arity or `TypeError` for invalid argument types.
    pub(crate) fn from_method_args(args: &[Value]) -> Result<Self, magnus::Error> {
        if let [method, url] = args
            && let Some(url) = RString::from_value(*url)
        {
            return Ok(Self {
                method: *Obj::<Method>::try_convert(*method)?,
                url: url.to_string()?,
                options: None,
            });
        }
        let scanned = scan_args::<(Obj<Method>, String), (), (), (), RHash, ()>(args)?;
        Ok(Self {
            method: *scanned.required.0,
            url: scanned.required.1,
            options: non_empty_hash(scanned.keywords),
        })
    }

    /// Send using the supplied Ruby client, or build a default client for a module call.
    ///
    /// # Errors
    ///
    /// Options are validated before accessing or building a client. An inherited client
    /// raises `Wreq::ForkError`. Runtime, interrupt, and transport errors propagate.
    pub(crate) fn send<'a, C>(self, ruby: &Ruby, client: C) -> Result<Response, magnus::Error>
    where
        C: Into<Option<&'a Client>>,
    {
        let client = client.into();
        let Self {
            method,
            url,
            options,
        } = self;

        match options {
            None => send_on_runtime(ruby, client, move |client| {
                client.request(method.into_ffi(), &url).send()
            }),
            Some(hash) => {
                let options = Builder::from_hash(ruby, hash)?;
                send_on_runtime(ruby, client, move |client| {
                    options
                        .apply_to(client.request(method.into_ffi(), &url))
                        .send()
                })
            }
        }
    }
}

/// A builder for per-request keyword options converted from a Ruby Hash.
#[deny(dead_code)]
#[derive(Educe, Deftly)]
#[educe(Default)]
#[derive_deftly(RubyArgs)]
struct Builder {
    /// The emulation option for the request.
    #[deftly(arg(defer))]
    emulation: Option<Emulation>,
    /// The HTTP version to use for the request.
    #[deftly(arg(defer))]
    version: Option<Version>,
    /// Whether to allow redirects.
    allow_redirects: Option<bool>,
    /// The maximum number of redirects to follow.
    #[deftly(arg(requires_enabled = "allow_redirects"))]
    max_redirects: Option<usize>,

    // ========= Timeout options =========
    /// The timeout to use for the request. (in seconds)
    timeout: Option<u64>,
    /// The read timeout to use for the request. (in seconds)
    read_timeout: Option<u64>,

    // ========= Headers & Cookies options =========
    /// Whether to enable default headers.
    default_headers: Option<bool>,
    /// The headers to use for the request.
    #[deftly(arg(defer))]
    headers: Option<Headers>,
    /// The original headers to use for the request.
    #[deftly(arg(defer))]
    orig_headers: Option<OrigHeaders>,
    /// The cookies to use for the request.
    #[deftly(arg(defer))]
    cookies: Option<Cookies>,

    // ========= Authentication options =========
    /// The authentication header value to use for the request.
    auth: Option<String>,
    /// The bearer authentication token to use for the request.
    bearer_auth: Option<String>,
    /// The basic authentication credentials to use for the request.
    #[deftly(arg(serde))]
    basic_auth: Option<(String, Option<String>)>,

    // ========= Network options =========
    /// The proxy to use for the request.
    #[deftly(arg(defer(last)))]
    proxy: Option<Proxy>,
    /// Bind to a local IP Address.
    local_address: Option<IpAddr>,
    /// Bind to an interface by `SO_BINDTODEVICE`.
    #[deftly(arg(supported = "SUPPORTS_INTERFACE"))]
    interface: Option<String>,

    // ========= Compression options =========
    /// Sets gzip as an accepted encoding.
    gzip: Option<bool>,
    /// Sets brotli as an accepted encoding.
    brotli: Option<bool>,
    /// Sets deflate as an accepted encoding.
    deflate: Option<bool>,
    /// Sets zstd as an accepted encoding.
    zstd: Option<bool>,

    // ========= Payload options =========
    /// The query parameters to use for the request.
    #[deftly(arg(serde))]
    query: Option<Query>,
    /// The form parameters to use for the request.
    #[deftly(arg(serde))]
    form: Option<Form>,
    /// The JSON body to use for the request.
    #[deftly(arg(present, defer))]
    json: Option<Json>,
    /// The body to use for the request.
    #[deftly(arg(consume))]
    body: Option<Body>,
}

impl Builder {
    /// Parse and validate per-request Ruby keyword options.
    fn from_hash(ruby: &Ruby, hash: RHash) -> Result<Self, magnus::Error> {
        Self::parse_ruby_hash(
            ruby,
            hash,
            |raw| {
                args::reject_conflicts(
                    ruby,
                    [
                        raw.body().supplied(),
                        raw.form().supplied(),
                        raw.json().supplied(),
                    ],
                )?;
                args::reject_conflicts(
                    ruby,
                    [
                        raw.auth().supplied(),
                        raw.bearer_auth().supplied(),
                        raw.basic_auth().supplied(),
                    ],
                )
            },
            |_| Ok(()),
        )
    }

    /// Apply configured options onto a native `wreq::RequestBuilder`.
    fn apply_to(self, mut builder: wreq::RequestBuilder) -> wreq::RequestBuilder {
        // Emulation, version, and redirect options.
        apply_option!(builder, self.emulation, |value| value.0);
        apply_option!(builder, self.version, |value| Version::into_ffi(value));
        match self.allow_redirects {
            Some(false) => {
                builder = builder.redirect(wreq::redirect::Policy::none());
            }
            Some(true) => {
                builder = builder.redirect(
                    self.max_redirects
                        .map(wreq::redirect::Policy::limited)
                        .unwrap_or_default(),
                );
            }
            None => {}
        }

        // Timeout options.
        apply_option!(builder, self.timeout, |seconds| Duration::from_secs(
            seconds
        ));
        apply_option!(builder, self.read_timeout, |seconds| Duration::from_secs(
            seconds
        ));

        // Headers & Cookies options.
        apply_option!(builder, self.default_headers);
        apply_option!(builder, self.headers, |value| value.0.into_inner());
        apply_option!(builder, self.orig_headers, |value| value.0);
        if let Some(cookies) = self.cookies {
            for cookie in cookies.0 {
                builder = builder.header(header::COOKIE, cookie);
            }
        }

        // Authentication options.
        apply_option!(builder, self.auth, |value| value.as_str());
        apply_option!(builder, self.bearer_auth);
        if let Some((username, password)) = self.basic_auth {
            builder = builder.basic_auth(username, password);
        }

        // Network options.
        apply_option!(builder, self.proxy);
        apply_option!(builder, self.local_address);
        cfg_select! {
            any(
                target_os = "android",
                target_os = "fuchsia",
                target_os = "illumos",
                target_os = "ios",
                target_os = "linux",
                target_os = "macos",
                target_os = "solaris",
                target_os = "tvos",
                target_os = "visionos",
                target_os = "watchos",
            ) => {
                apply_option!(builder, self.interface);
            }
            _ => {
                let _ = self.interface;
            }
        }

        // Compression options.
        apply_option!(builder, self.gzip);
        apply_option!(builder, self.brotli);
        apply_option!(builder, self.deflate);
        apply_option!(builder, self.zstd);

        // Payload options.
        apply_option!(builder, self.query, |value| &value);
        apply_option!(builder, self.form, |value| &value);
        apply_option!(builder, self.json, |value| &value);
        if let Some(body) = self.body {
            builder = builder.body(wreq::Body::from(body));
        }

        builder
    }
}

/// Collapse an empty Ruby Hash to `None` so it takes the zero-option fast path.
#[inline]
fn non_empty_hash(hash: RHash) -> Option<RHash> {
    (!hash.is_empty()).then_some(hash)
}

/// Resolve the client under the GVL, then build and poll the request on its runtime.
fn send_on_runtime<F, Fut>(
    ruby: &Ruby,
    client: Option<&Client>,
    make_future: F,
) -> Result<Response, magnus::Error>
where
    F: FnOnce(wreq::Client) -> Fut + Send,
    Fut: Future<Output = wreq::Result<wreq::Response>> + Send,
{
    let (client, runtime, make_future) = match client {
        Some(client) => (
            client.inner.get(ruby)?.clone(),
            client.runtime.clone(),
            make_future,
        ),
        None => {
            // Building the default client releases the GVL while request options
            // may already own an upload receiver detached from its BodySender.
            let pending = ProcessLocal::new(make_future);
            let client = Client::build(ruby, Default::default())?;
            (client, RuntimeHandle::Default, pending.into_inner(ruby)?)
        }
    };
    // Ruby can fork while reacquiring the GVL, even before exposing the response.
    runtime
        .block_on_with(ruby, || {
            make_future(client).map_ok(|response| Response::from_stream(response, runtime.clone()))
        })?
        .map_err(|err| wreq_error(ruby, err))
}

#[cfg(all(test, unix))]
pub(crate) fn check_pending_module_upload(ruby: &Ruby) -> Result<(), magnus::Error> {
    use std::sync::Arc;

    use bytes::Bytes;
    use magnus::prelude::*;
    use tokio::sync::mpsc;

    use crate::gvl::tests::{queue_for_next_call, signal_caller};

    let probe = Arc::<[u8]>::from(&b"ok"[..]);
    let (tx, rx) = mpsc::channel(1);
    tx.try_send(Bytes::from_owner(probe.clone())).unwrap();
    drop(tx);
    let body = Body::Stream(super::body::stream::ReceiverStream::new(rx));

    let owner = std::process::id();
    ruby.eval::<Value>(
        "Signal.trap(:USR1) { $upload_child = fork; raise Interrupt, 'cancel pending upload' }",
    )?;
    queue_for_next_call(ruby, signal_caller)?;
    let result = send_on_runtime(ruby, None, move |_| async move {
        drop(body);
        Ok(http::Response::new("ok").into())
    });
    let interrupted = result.is_err_and(|err| {
        err.is_kind_of(ruby.exception_interrupt()) && err.to_string() == "cancel pending upload"
    });
    if std::process::id() != owner {
        // Dropping the inherited receiver would release the queued chunk.
        let skipped_drop = Arc::strong_count(&probe) == 2;
        ruby.module_process()
            .funcall::<_, _, Value>("exit!", (interrupted && skipped_drop,))?;
    } else {
        let success: bool = ruby.eval("Process.wait2($upload_child).last.success?")?;
        assert!(success, "child must preserve the upload and Ruby interrupt");
        assert!(interrupted, "owner must receive the Ruby interrupt");
        assert_eq!(Arc::strong_count(&probe), 1, "owner must drop the receiver");
    }
    Ok(())
}

#[cfg(all(test, unix))]
pub(crate) fn check_fork_at_response_return(ruby: &Ruby) -> Result<(), magnus::Error> {
    use magnus::{exception::ExceptionClass, prelude::*};

    use crate::gvl::tests::signal_caller;

    let fork_error: ExceptionClass = ruby.eval("Wreq::ForkError")?;
    let owner = std::process::id();
    ruby.eval::<Value>("Signal.trap(:USR1) { $response_child = fork }")?;
    for read_body in [false, true] {
        // Signal during the final poll, not while awaiting network readiness:
        // Ruby will run the trap after the callback has produced its output.
        let result = if read_body {
            let body = wreq::Body::wrap_stream(futures_util::stream::once(async move {
                signal_caller();
                Ok::<_, std::io::Error>("ok")
            }));
            let response =
                Response::from_stream(http::Response::new(body).into(), RuntimeHandle::Default);
            Response::bytes(ruby, &response).map(|bytes| bytes == "ok")
        } else {
            send_on_runtime(ruby, None, |_| async move {
                signal_caller();
                Ok(http::Response::new("ok").into())
            })
            .and_then(|response| Response::code(ruby, &response))
            .map(|code| code == 200)
        };
        if std::process::id() != owner {
            // Do not unwind into the inherited Rust test harness in the child.
            let rejected = result.is_err_and(|err| err.is_kind_of(fork_error));
            ruby.module_process()
                .funcall::<_, _, Value>("exit!", (rejected,))?;
            return Ok(());
        }
        assert!(result?);
        let status: i32 = ruby.eval("Process.wait2($response_child).last.to_i")?;
        assert_eq!(status, 0, "fork at body read: {read_body}");
    }
    Ok(())
}
