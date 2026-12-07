use std::{net::IpAddr, time::Duration};

use derive_deftly::Deftly;
use educe::Educe;
use http::header;
use magnus::{RHash, Ruby, TryConvert, Value, scan_args::scan_args, typed_data::Obj};
use wreq::{Client, Proxy};

use super::body::{Body, form::Form, json::Json};
use crate::{
    arch::SUPPORTS_INTERFACE,
    client::{query::Query, resp::Response},
    cookie::Cookies,
    emulate::Emulation,
    error::wreq_error,
    header::{Headers, OrigHeaders},
    http::{Method, Version},
    options::{Validator, derive_deftly_template_RubyOptions},
    rt::RuntimeHandle,
};

/// Redirect configuration shared between `Client::Builder` and [`Request`].
pub(super) struct RedirectOptions {
    allow: Option<bool>,
    max: Option<usize>,
}

impl RedirectOptions {
    /// Capture the raw redirect option fields from a builder or request.
    #[inline]
    pub(super) const fn new(allow: Option<bool>, max: Option<usize>) -> Self {
        Self { allow, max }
    }

    /// Enforce that `:max_redirects` is only accepted when `:allow_redirects` is `true`.
    ///
    /// # Errors
    ///
    /// Returns `ArgumentError` when `:max_redirects` is set without `:allow_redirects => true`.
    pub(super) fn validate(self, ruby: &Ruby) -> Result<(), magnus::Error> {
        Validator::new(ruby)
            .require_when_present(
                "max_redirects",
                self.max.is_some(),
                self.allow == Some(true),
                ":allow_redirects to be true",
            )
            .finish()
    }

    /// Build a `wreq::redirect::Policy` when redirects were explicitly configured.
    #[inline]
    pub(super) fn into_policy(self) -> Option<wreq::redirect::Policy> {
        match self.allow {
            Some(false) => Some(wreq::redirect::Policy::none()),
            Some(true) => Some(
                self.max
                    .map(wreq::redirect::Policy::limited)
                    .unwrap_or_default(),
            ),
            None => None,
        }
    }
}

/// The parameters for a request.
#[derive(Educe, Deftly)]
#[educe(Default)]
#[derive_deftly(RubyOptions)]
pub struct Request {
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

impl Request {
    /// Create a new [`Request`] from Ruby keyword arguments.
    ///
    /// # Errors
    ///
    /// Returns before network I/O for unknown, duplicate, unsupported,
    /// conflicting, ineffective, or invalid option values.
    pub fn new(ruby: &Ruby, hash: RHash) -> Result<Self, magnus::Error> {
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
            |req| RedirectOptions::new(req.allow_redirects, req.max_redirects).validate(ruby),
        )
    }

    /// Apply configured options onto a native `wreq::RequestBuilder`.
    fn apply_to(mut self, mut builder: wreq::RequestBuilder) -> wreq::RequestBuilder {
        // Emulation options.
        apply_option!(set_if_some_inner, builder, self.emulation, emulation);

        // Version options.
        apply_option!(
            set_if_some_map,
            builder,
            self.version,
            version,
            Version::into_ffi
        );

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

        // Headers options.
        apply_option!(set_if_some_into_inner, builder, self.headers, headers);
        apply_option!(set_if_some_inner, builder, self.orig_headers, orig_headers);
        apply_option!(set_if_some, builder, self.default_headers, default_headers);

        // Cookies options.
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

        // Allow redirects options.
        if let Some(policy) =
            RedirectOptions::new(self.allow_redirects, self.max_redirects.take()).into_policy()
        {
            builder = builder.redirect(policy);
        }

        // Compression options.
        apply_option!(set_if_some, builder, self.gzip, gzip);
        apply_option!(set_if_some, builder, self.brotli, brotli);
        apply_option!(set_if_some, builder, self.deflate, deflate);
        apply_option!(set_if_some, builder, self.zstd, zstd);

        // Query, form, JSON, and raw/streaming body options.
        apply_option!(set_if_some_ref, builder, self.query, query);
        apply_option!(set_if_some_ref, builder, self.form, form);
        apply_option!(set_if_some_ref, builder, self.json, json);
        if let Some(body) = self.body.take() {
            builder = builder.body(wreq::Body::from(body));
        }

        builder
    }
}

/// Parsed Ruby request invocation ready to resolve a client and execute.
///
/// Keeping invocation parsing separate from [`Request`] avoids placing `Request`
/// on the stack for 0-kwarg calls while preserving pre-client option validation
/// for module-level requests.
pub(super) struct RequestCall {
    method: Method,
    url: String,
    options: Option<RHash>,
}

impl RequestCall {
    /// Construct a parsed invocation, collapsing empty option hashes to `None`.
    #[inline]
    fn new(method: Method, url: String, options: Option<RHash>) -> Self {
        Self {
            method,
            url,
            options: options.filter(|hash| !hash.is_empty()),
        }
    }

    /// Parse `(url, **options)` for a fixed HTTP method.
    ///
    /// # Errors
    ///
    /// Returns `ArgumentError` for invalid arity or `TypeError` for invalid argument types.
    pub(super) fn from_url_args(method: Method, args: &[Value]) -> Result<Self, magnus::Error> {
        match args {
            [url] => Ok(Self::new(method, String::try_convert(*url)?, None)),
            [url, opts] => match RHash::from_value(*opts) {
                Some(hash) => Ok(Self::new(method, String::try_convert(*url)?, Some(hash))),
                None => Self::scan_url_args(method, args),
            },
            _ => Self::scan_url_args(method, args),
        }
    }

    /// Parse `(method, url, **options)` for dynamic-method requests.
    ///
    /// # Errors
    ///
    /// Returns `ArgumentError` for invalid arity or `TypeError` for invalid argument types.
    pub(super) fn from_method_args(args: &[Value]) -> Result<Self, magnus::Error> {
        match args {
            [method, url] => Ok(Self::new(
                *Obj::<Method>::try_convert(*method)?,
                String::try_convert(*url)?,
                None,
            )),
            [method, url, opts] => match RHash::from_value(*opts) {
                Some(hash) => Ok(Self::new(
                    *Obj::<Method>::try_convert(*method)?,
                    String::try_convert(*url)?,
                    Some(hash),
                )),
                None => Self::scan_method_args(args),
            },
            _ => Self::scan_method_args(args),
        }
    }

    /// Validate any options, resolve the native client via `get_client`, and send
    /// the request in a single no-GVL call.
    ///
    /// # Errors
    ///
    /// Returns Ruby option validation errors before calling `get_client`,
    /// followed by client resolution, `Wreq::ForkError`, `Wreq::InterruptError`,
    /// or mapped `wreq` errors.
    pub(super) fn send(
        self,
        ruby: &Ruby,
        runtime: RuntimeHandle,
        get_client: impl FnOnce() -> Result<Client, magnus::Error>,
    ) -> Result<Response, magnus::Error> {
        match self.options {
            None => {
                let client = get_client()?;
                Self::execute(ruby, runtime, client, self.method, self.url, |b| b)
            }
            Some(hash) => {
                Self::send_with_options(ruby, runtime, self.method, self.url, hash, get_client)
            }
        }
    }

    /// Fallback `scan_args` parser for unusual `(url, **options)` arities or types.
    fn scan_url_args(method: Method, args: &[Value]) -> Result<Self, magnus::Error> {
        let scanned = scan_args::<(String,), (), (), (), RHash, ()>(args)?;
        Ok(Self::new(
            method,
            scanned.required.0,
            Some(scanned.keywords),
        ))
    }

    /// Fallback `scan_args` parser for unusual `(method, url, **options)` arities or types.
    fn scan_method_args(args: &[Value]) -> Result<Self, magnus::Error> {
        let scanned = scan_args::<(Obj<Method>, String), (), (), (), RHash, ()>(args)?;
        Ok(Self::new(
            *scanned.required.0,
            scanned.required.1,
            Some(scanned.keywords),
        ))
    }

    /// Parse [`Request`] options, resolve the client, and apply options off the GVL.
    fn send_with_options(
        ruby: &Ruby,
        runtime: RuntimeHandle,
        method: Method,
        url: String,
        hash: RHash,
        get_client: impl FnOnce() -> Result<Client, magnus::Error>,
    ) -> Result<Response, magnus::Error> {
        let request = Request::new(ruby, hash)?;
        let client = get_client()?;
        Self::execute(ruby, runtime, client, method, url, move |builder| {
            request.apply_to(builder)
        })
    }

    /// Build and send an HTTP request on `runtime` in a single no-GVL call.
    fn execute(
        ruby: &Ruby,
        runtime: RuntimeHandle,
        client: Client,
        method: Method,
        url: String,
        configure: impl FnOnce(wreq::RequestBuilder) -> wreq::RequestBuilder,
    ) -> Result<Response, magnus::Error> {
        let response = runtime
            .block_on_with(ruby, move || {
                configure(client.request(method.into_ffi(), &url)).send()
            })?
            .map_err(|err| wreq_error(ruby, err))?;

        Ok(Response::from_stream(response, runtime))
    }
}
