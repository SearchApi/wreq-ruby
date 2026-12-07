use std::{net::IpAddr, time::Duration};

use derive_deftly::Deftly;
use educe::Educe;
use http::header;
use magnus::{RHash, Ruby};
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
            |req| {
                Validator::new(ruby)
                    .require_when_present(
                        stringify!(max_redirects),
                        req.max_redirects.is_some(),
                        req.allow_redirects == Some(true),
                        ":allow_redirects to be true",
                    )
                    .finish()
            },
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
        };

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

/// Build and send an HTTP request on `runtime` in a single no-GVL call.
///
/// # Errors
///
/// Returns `Wreq::ForkError`, `Wreq::InterruptError`, or the mapped `wreq` error.
pub(crate) fn execute_request<U: AsRef<str>>(
    ruby: &Ruby,
    runtime: RuntimeHandle,
    client: Client,
    method: Method,
    url: U,
    request: Option<Request>,
) -> Result<Response, magnus::Error> {
    let response = runtime
        .block_on_with(ruby, move || {
            let mut builder = client.request(method.into_ffi(), url.as_ref());
            if let Some(request) = request {
                builder = request.apply_to(builder);
            }
            builder.send()
        })?
        .map_err(|err| wreq_error(ruby, err))?;

    Ok(Response::from_stream(response, runtime))
}
