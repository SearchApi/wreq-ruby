use std::{net::IpAddr, time::Duration};

use derive_deftly::Deftly;
use educe::Educe;
use http::header;
use magnus::{RHash, Ruby, TryConvert, Value, scan_args::scan_args, typed_data::Obj};
use wreq::{Client, Proxy};

use super::body::{Body, form::Form, json::Json};
use crate::{
    arch::SUPPORTS_INTERFACE,
    client::{
        query::Query,
        resp::{Response, collect_response},
    },
    cookie::Cookies,
    emulate::Emulation,
    error::wreq_error,
    header::{Headers, OrigHeaders},
    http::{Method, Version},
    options::{Validator, derive_deftly_template_RubyOptions},
    rt::RuntimeHandle,
};

/// A parsed Ruby HTTP request ready to resolve a client and execute.
///
/// Holds `(method, url)` plus an optional non-empty options Hash so 0-kwarg
/// requests skip [`Builder`] construction completely, while module-level
/// requests still validate options before building a default client.
pub(super) struct Request {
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
    pub(super) fn from_url_args(method: Method, args: &[Value]) -> Result<Self, magnus::Error> {
        if let [url, tail @ ..] = args
            && let Some(options) = split_optional_hash(tail)
        {
            return Ok(Self {
                method,
                url: String::try_convert(*url)?,
                options,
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
    pub(super) fn from_method_args(args: &[Value]) -> Result<Self, magnus::Error> {
        if let [method, url, tail @ ..] = args
            && let Some(options) = split_optional_hash(tail)
        {
            return Ok(Self {
                method: *Obj::<Method>::try_convert(*method)?,
                url: String::try_convert(*url)?,
                options,
            });
        }
        let scanned = scan_args::<(Obj<Method>, String), (), (), (), RHash, ()>(args)?;
        Ok(Self {
            method: *scanned.required.0,
            url: scanned.required.1,
            options: non_empty_hash(scanned.keywords),
        })
    }

    /// Validate any options, resolve the native client via `get_client`, and send
    /// the request on `runtime`.
    ///
    /// Without a Ruby block, collects the full response body in a single no-GVL
    /// call and returns a buffered [`Response`]. With a Ruby block, yields a
    /// streaming [`Response`], closes any unconsumed stream on block exit, and
    /// returns the block's result.
    ///
    /// # Errors
    ///
    /// Returns Ruby option validation errors before calling `get_client`,
    /// followed by client resolution, `Wreq::ForkError`, `Wreq::InterruptError`,
    /// mapped `wreq` errors, or any exception/jump raised by the Ruby block.
    pub(super) fn send(
        self,
        ruby: &Ruby,
        runtime: RuntimeHandle,
        get_client: impl FnOnce() -> Result<Client, magnus::Error>,
    ) -> Result<Value, magnus::Error> {
        let Self {
            method,
            url,
            options,
        } = self;

        match options {
            None => {
                let client = get_client()?;
                send_on_runtime(ruby, runtime, move || {
                    client.request(method.into_ffi(), &url).send()
                })
            }
            Some(hash) => {
                let options = Builder::from_hash(ruby, hash)?;
                let client = get_client()?;
                send_on_runtime(ruby, runtime, move || {
                    options
                        .apply_to(client.request(method.into_ffi(), &url))
                        .send()
                })
            }
        }
    }
}

/// A builder for per-request keyword options converted from a Ruby Hash.
#[derive(Educe, Deftly)]
#[educe(Default)]
#[derive_deftly(RubyOptions)]
struct Builder {
    /// The emulation option for the request.
    emulation: Option<Emulation>,
    /// The HTTP version to use for the request.
    version: Option<Version>,
    /// Whether to allow redirects.
    allow_redirects: Option<bool>,
    /// The maximum number of redirects to follow.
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
    headers: Option<Headers>,
    /// The original headers to use for the request.
    orig_headers: Option<OrigHeaders>,
    /// The cookies to use for the request.
    cookies: Option<Cookies>,

    // ========= Authentication options =========
    /// The authentication header value to use for the request.
    auth: Option<String>,
    /// The bearer authentication token to use for the request.
    bearer_auth: Option<String>,
    /// The basic authentication credentials to use for the request.
    #[deftly(option(serde))]
    basic_auth: Option<(String, Option<String>)>,

    // ========= Network options =========
    /// The proxy to use for the request.
    proxy: Option<Proxy>,
    /// Bind to a local IP Address.
    local_address: Option<IpAddr>,
    /// Bind to an interface by `SO_BINDTODEVICE`.
    #[deftly(option(supported = "SUPPORTS_INTERFACE"))]
    #[allow(dead_code)]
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
    #[deftly(option(serde))]
    query: Option<Query>,
    /// The form parameters to use for the request.
    #[deftly(option(serde))]
    form: Option<Form>,
    /// The JSON body to use for the request.
    #[deftly(option(present))]
    json: Option<Json>,
    /// The body to use for the request.
    #[deftly(option(defer))]
    body: Option<Body>,
}

impl Builder {
    /// Parse and validate per-request Ruby keyword options.
    fn from_hash(ruby: &Ruby, hash: RHash) -> Result<Self, magnus::Error> {
        Self::parse_ruby_hash(
            ruby,
            hash,
            |raw| {
                Validator::new(ruby)
                    .reject_conflicts([
                        (stringify!(body), raw.is_non_nil_body()),
                        (stringify!(form), raw.is_non_nil_form()),
                        (stringify!(json), raw.is_present_json()),
                    ])
                    .reject_conflicts([
                        (stringify!(auth), raw.is_non_nil_auth()),
                        (stringify!(bearer_auth), raw.is_non_nil_bearer_auth()),
                        (stringify!(basic_auth), raw.is_non_nil_basic_auth()),
                    ])
                    .finish()
            },
            |opts| {
                Validator::new(ruby)
                    .require_when_present(
                        stringify!(max_redirects),
                        opts.max_redirects.is_some(),
                        opts.allow_redirects == Some(true),
                        ":allow_redirects to be true",
                    )
                    .finish()
            },
        )
    }

    /// Apply configured options onto a native `wreq::RequestBuilder`.
    fn apply_to(mut self, mut builder: wreq::RequestBuilder) -> wreq::RequestBuilder {
        // Emulation, version, and redirect options.
        apply_option!(set_if_some_inner, builder, self.emulation, emulation);
        apply_option!(
            set_if_some_map,
            builder,
            self.version,
            version,
            Version::into_ffi
        );
        match self.allow_redirects {
            Some(false) => {
                builder = builder.redirect(wreq::redirect::Policy::none());
            }
            Some(true) => {
                builder = builder.redirect(
                    self.max_redirects
                        .take()
                        .map(wreq::redirect::Policy::limited)
                        .unwrap_or_default(),
                );
            }
            None => {}
        }

        // Timeout options.
        apply_option!(
            set_if_some_map,
            builder,
            self.timeout,
            timeout,
            Duration::from_secs
        );
        apply_option!(
            set_if_some_map,
            builder,
            self.read_timeout,
            read_timeout,
            Duration::from_secs
        );

        // Headers & Cookies options.
        apply_option!(set_if_some, builder, self.default_headers, default_headers);
        apply_option!(set_if_some_into_inner, builder, self.headers, headers);
        apply_option!(set_if_some_inner, builder, self.orig_headers, orig_headers);
        if let Some(cookies) = self.cookies.take() {
            for cookie in cookies.0 {
                builder = builder.header(header::COOKIE, cookie);
            }
        }

        // Authentication options.
        apply_option!(
            set_if_some_map_ref,
            builder,
            self.auth,
            auth,
            AsRef::<str>::as_ref
        );
        apply_option!(set_if_some, builder, self.bearer_auth, bearer_auth);
        if let Some(basic_auth) = self.basic_auth.take() {
            builder = builder.basic_auth(basic_auth.0, basic_auth.1);
        }

        // Network options.
        apply_option!(set_if_some, builder, self.proxy, proxy);
        apply_option!(set_if_some, builder, self.local_address, local_address);
        #[cfg(any(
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
        ))]
        apply_option!(set_if_some, builder, self.interface, interface);

        // Compression options.
        apply_option!(set_if_some, builder, self.gzip, gzip);
        apply_option!(set_if_some, builder, self.brotli, brotli);
        apply_option!(set_if_some, builder, self.deflate, deflate);
        apply_option!(set_if_some, builder, self.zstd, zstd);

        // Payload options.
        apply_option!(set_if_some_ref, builder, self.query, query);
        apply_option!(set_if_some_ref, builder, self.form, form);
        apply_option!(set_if_some_ref, builder, self.json, json);
        if let Some(body) = self.body.take() {
            builder = builder.body(wreq::Body::from(body));
        }

        builder
    }
}

/// Extract an optional trailing options Hash on the common 0- or 1-kwarg path.
///
/// Returns `None` when the tail needs full `scan_args` error reporting.
#[inline]
fn split_optional_hash(tail: &[Value]) -> Option<Option<RHash>> {
    match tail {
        [] => Some(None),
        [opts] => RHash::from_value(*opts).map(non_empty_hash),
        _ => None,
    }
}

/// Collapse an empty Ruby Hash to `None` so it takes the zero-option fast path.
#[inline]
fn non_empty_hash(hash: RHash) -> Option<RHash> {
    (!hash.is_empty()).then_some(hash)
}

/// Drive a `wreq` request future on `runtime` without the GVL.
///
/// Without a Ruby block, collects the full response body in the same no-GVL
/// call and returns a buffered [`Response`]. With a Ruby block, awaits headers
/// first, yields a streaming [`Response`], closes any unconsumed stream on
/// block exit, and returns the block's evaluated value.
fn send_on_runtime<F, Fut>(
    ruby: &Ruby,
    runtime: RuntimeHandle,
    make_future: F,
) -> Result<Value, magnus::Error>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = wreq::Result<wreq::Response>> + Send + 'static,
{
    if ruby.block_given() {
        let response = runtime
            .block_on_with(ruby, make_future)?
            .map_err(|err| wreq_error(ruby, err))?;
        let wrapped = ruby.obj_wrap(Response::from_stream(response, runtime));
        let result: Result<Value, magnus::Error> = ruby.yield_value(wrapped);
        wrapped.close_after_block(ruby, result.is_ok());
        return result;
    }

    let (response, content_length, bytes) = runtime
        .block_on_with(ruby, move || {
            let pending = make_future();
            async move { collect_response(pending.await?).await }
        })?
        .map_err(|err| wreq_error(ruby, err))?;

    Ok(ruby.into_value(Response::from_buffered(
        response,
        content_length,
        bytes,
        runtime,
    )))
}
