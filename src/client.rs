pub(crate) mod body;
pub mod resp;

mod ca;
mod param;
mod query;
mod req;

use std::{net::IpAddr, path::PathBuf, time::Duration};

use derive_deftly::Deftly;
use educe::Educe;
use magnus::{Module, Object, RModule, Ruby, Value, function, method, typed_data::Obj};
use wreq::Proxy;

use crate::{
    arch::{ProcessLocal, SUPPORTS_INTERFACE, SUPPORTS_TCP_USER_TIMEOUT},
    args::{self, derive_deftly_template_RubyArgs},
    client::{req::Request, resp::Response},
    cookie::Jar,
    emulate::Emulation,
    error::wreq_error,
    gvl,
    header::{Headers, OrigHeaders, UserAgent},
    http::Method,
    rt::RuntimeHandle,
};

/// A builder for `Client`.
#[derive(Educe, Deftly)]
#[educe(Default)]
#[deftly(apply_fields)]
#[derive_deftly(RubyArgs)]
struct Builder {
    /// The emulation option for the client.
    emulation: Option<Emulation>,
    /// The user agent to use for the client.
    user_agent: Option<UserAgent>,
    /// The headers to use for the client.
    headers: Option<Headers>,
    /// The original headers to use for the client.
    orig_headers: Option<OrigHeaders>,
    /// Whether to use referer.
    referer: Option<bool>,
    /// Whether to allow redirects.
    allow_redirects: Option<bool>,
    /// The maximum number of redirects to follow.
    max_redirects: Option<usize>,

    // ========= Cookie options =========
    /// Whether to use cookie store.
    cookie_store: Option<bool>,
    /// Whether to use cookie store provider.
    cookie_provider: Option<Obj<Jar>>,

    // ========= Timeout options =========
    /// The timeout to use for the client. (in seconds)
    timeout: Option<u64>,
    /// The connect timeout to use for the client. (in seconds)
    connect_timeout: Option<u64>,
    /// The read timeout to use for the client. (in seconds)
    read_timeout: Option<u64>,

    // ========= TCP options =========
    /// Set that all sockets have `SO_KEEPALIVE` set with the supplied duration. (in seconds)
    tcp_keepalive: Option<u64>,
    /// Set the interval between TCP keepalive probes. (in seconds)
    tcp_keepalive_interval: Option<u64>,
    /// Set the number of retries for TCP keepalive.
    tcp_keepalive_retries: Option<u32>,
    /// Set an optional user timeout for TCP sockets. (in seconds)
    #[deftly(arg(supported = "SUPPORTS_TCP_USER_TIMEOUT"))]
    tcp_user_timeout: Option<u64>,
    /// Set that all sockets have `NO_DELAY` set.
    tcp_nodelay: Option<bool>,
    /// Set that all sockets have `SO_REUSEADDR` set.
    tcp_reuse_address: Option<bool>,

    // ========= Connection pool options =========
    /// Set an optional timeout for idle sockets being kept-alive. (in seconds)
    pool_idle_timeout: Option<u64>,
    /// Sets the maximum idle connection per host allowed in the pool.
    pool_max_idle_per_host: Option<usize>,
    /// Sets the maximum number of connections in the pool.
    pool_max_size: Option<usize>,

    // ========= Protocol options =========
    /// Whether to use the HTTP/1 protocol only.
    http1_only: Option<bool>,
    /// Whether to use the HTTP/2 protocol only.
    http2_only: Option<bool>,
    /// Whether to use HTTPS only.
    https_only: Option<bool>,

    // ========= TLS options =========
    /// Whether to verify TLS certificates.
    verify: Option<bool>,
    /// Whether to retain peer certificate data on responses.
    tls_info: Option<bool>,
    /// Path to a PEM CA bundle that replaces the default trust store.
    ca_file: Option<PathBuf>,
    /// Raw PEM certificate content that replaces the default trust store.
    ca_pem: Option<String>,
    /// Path to a PEM CA bundle added to the TLS backend's default certificate paths.
    additional_ca_file: Option<PathBuf>,
    /// Raw PEM certificate content added to the TLS backend's default certificate paths.
    additional_ca_pem: Option<String>,

    // ========= Network options =========
    /// Whether to disable the proxy for the client.
    no_proxy: Option<bool>,
    /// The proxy to use for the client.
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
}

#[magnus::wrap(class = "Wreq::Client", free_immediately, size)]
pub struct Client {
    inner: ProcessLocal<wreq::Client>,
    runtime: RuntimeHandle,
}

impl Client {
    /// Create a new [`Client`] with the given keyword arguments.
    ///
    /// # Errors
    ///
    /// Extra arguments, unknown or duplicate keys, unsupported options, and
    /// conflicting or ineffective combinations raise `ArgumentError`. Conversion
    /// errors retain their Ruby class and name the option. An inherited cookie
    /// provider raises `Wreq::ForkError`. Native client build errors propagate.
    pub fn new(ruby: &Ruby, args: &[Value]) -> Result<Self, magnus::Error> {
        let params = match args::optional_hash::<Self>(ruby, args)? {
            None => Builder::default(),
            Some(hash) => Builder::parse_ruby_hash(
                ruby,
                hash,
                |raw| {
                    args::reject_conflicts(
                        ruby,
                        [raw.http1_only().enabled(), raw.http2_only().enabled()],
                    )?;
                    args::reject_conflicts(
                        ruby,
                        [raw.proxy().supplied(), raw.no_proxy().enabled()],
                    )?;
                    args::reject_conflicts(
                        ruby,
                        [
                            raw.ca_file().supplied(),
                            raw.ca_pem().supplied(),
                            raw.additional_ca_file().supplied(),
                            raw.additional_ca_pem().supplied(),
                        ],
                    )
                },
                |opts| args::require_enabled!(ruby, opts, max_redirects => allow_redirects),
            )?,
        };

        Self::build(ruby, params).map(|client| Self {
            inner: ProcessLocal::new(client),
            runtime: RuntimeHandle::Default,
        })
    }

    /// Build the default client through the same fallible path as `new`.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::BuilderError`, `Wreq::TlsError`, or another mapped native
    /// initialization error without unwinding through Ruby.
    pub(crate) fn default_client(ruby: &Ruby) -> Result<wreq::Client, magnus::Error> {
        Self::build(ruby, Builder::default())
    }

    /// Apply validated parameters and build the native client without the GVL.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` if the cookie provider belongs to a parent
    /// process or `ArgumentError` if a CA file cannot be read. Native build
    /// failures are mapped only after the GVL has been reacquired.
    fn build(ruby: &Ruby, params: Builder) -> Result<wreq::Client, magnus::Error> {
        let params = params.into_fields();
        let cookie_provider = params
            .cookie_provider
            .map(|jar| jar.clone_store(ruby))
            .transpose()?;
        let ca_bundle = ca::CaBundle::from_options(
            ruby,
            params.ca_file,
            params.ca_pem,
            params.additional_ca_file,
            params.additional_ca_pem,
        )?;
        let result = gvl::nogvl(|| {
            let mut builder = wreq::Client::builder();

            // Emulation options.
            apply_option!(builder, params.emulation, |value| value.0);

            // User agent options.
            apply_option!(builder, params.user_agent, |value| value.0);

            // Headers options.
            apply_option!(builder, params.headers => default_headers, |value| value.0.into_inner());
            apply_option!(builder, params.orig_headers, |value| value.0);

            // Allow redirects options.
            apply_option!(builder, params.referer);
            match params.allow_redirects {
                Some(false) => {
                    builder = builder.redirect(wreq::redirect::Policy::none());
                }
                Some(true) => {
                    builder = builder.redirect(
                        params
                            .max_redirects
                            .map(wreq::redirect::Policy::limited)
                            .unwrap_or_default(),
                    );
                }
                None => {}
            }

            // Cookie options.
            apply_option!(builder, params.cookie_store);
            if let Some(store) = cookie_provider {
                builder = builder.cookie_provider(store);
            }

            // TCP options.
            apply_option!(
                builder,
                params.tcp_keepalive,
                |seconds| Duration::from_secs(seconds)
            );
            apply_option!(builder, params.tcp_keepalive_interval, |seconds| {
                Duration::from_secs(seconds)
            });
            apply_option!(builder, params.tcp_keepalive_retries);
            cfg_select! {
                any(target_os = "android", target_os = "fuchsia", target_os = "linux") => {
                    apply_option!(builder, params.tcp_user_timeout, |seconds| Duration::from_secs(seconds));
                }
                _ => {
                    let _ = params.tcp_user_timeout;
                }
            }
            apply_option!(builder, params.tcp_nodelay);
            apply_option!(builder, params.tcp_reuse_address);

            // Timeout options.
            apply_option!(builder, params.timeout, |seconds| Duration::from_secs(
                seconds
            ));
            apply_option!(builder, params.connect_timeout, |seconds| {
                Duration::from_secs(seconds)
            });
            apply_option!(builder, params.read_timeout, |seconds| Duration::from_secs(
                seconds
            ));

            // Pool options.
            apply_option!(builder, params.pool_idle_timeout, |seconds| {
                Duration::from_secs(seconds)
            });
            apply_option!(builder, params.pool_max_idle_per_host);
            apply_option!(builder, params.pool_max_size);

            // Protocol options.
            if params.http1_only == Some(true) {
                builder = builder.http1_only();
            }
            if params.http2_only == Some(true) {
                builder = builder.http2_only();
            }
            apply_option!(builder, params.https_only);

            // TLS options.
            apply_option!(builder, params.verify => tls_cert_verification);
            apply_option!(builder, params.tls_info);

            if let Some(bundle) = ca_bundle {
                builder = builder.tls_cert_store(bundle.into_cert_store()?);
            }

            // Network options.
            apply_option!(builder, params.proxy);
            if params.no_proxy == Some(true) {
                builder = builder.no_proxy();
            }
            apply_option!(builder, params.local_address);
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
                    apply_option!(builder, params.interface);
                }
                _ => {
                    let _ = params.interface;
                }
            }

            // Compression options.
            apply_option!(builder, params.gzip);
            apply_option!(builder, params.brotli);
            apply_option!(builder, params.deflate);
            apply_option!(builder, params.zstd);

            builder.build()
        });

        // Ruby exceptions must be created after the GVL has been reacquired.
        result.map_err(|err| wreq_error(ruby, err))
    }

    /// Clone the native client handle in the process that created it.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` when the client was inherited from a parent
    /// process.
    fn native_client(&self, ruby: &Ruby) -> Result<wreq::Client, magnus::Error> {
        self.inner.get(ruby).cloned()
    }
}

impl Client {
    /// Send a request through a newly built default client.
    ///
    /// Request arguments are validated before the native client is built, so
    /// invalid options fail without initializing a connection pool.
    pub(crate) fn request_with_default_client(
        ruby: &Ruby,
        args: &[Value],
    ) -> Result<Response, magnus::Error> {
        Request::from_method_args(args)?
            .send(ruby, RuntimeHandle::Default, || Self::default_client(ruby))
    }

    /// Send a request with `method` through a newly built default client.
    ///
    /// Request arguments are validated before the native client is built, so
    /// invalid options fail without initializing a connection pool.
    pub(crate) fn execute_with_default_client(
        ruby: &Ruby,
        method: Method,
        args: &[Value],
    ) -> Result<Response, magnus::Error> {
        Request::from_url_args(method, args)?
            .send(ruby, RuntimeHandle::Default, || Self::default_client(ruby))
    }

    /// Send a request with a fixed HTTP method on this client.
    #[inline]
    fn execute(
        &self,
        ruby: &Ruby,
        method: Method,
        args: &[Value],
    ) -> Result<Response, magnus::Error> {
        Request::from_url_args(method, args)?
            .send(ruby, self.runtime.clone(), || self.native_client(ruby))
    }

    /// Send a HTTP request.
    #[inline]
    pub fn request(ruby: &Ruby, rb_self: &Self, args: &[Value]) -> Result<Response, magnus::Error> {
        Request::from_method_args(args)?.send(ruby, rb_self.runtime.clone(), || {
            rb_self.native_client(ruby)
        })
    }

    /// Send a GET request.
    #[inline]
    pub fn get(ruby: &Ruby, rb_self: &Self, args: &[Value]) -> Result<Response, magnus::Error> {
        rb_self.execute(ruby, Method::GET, args)
    }

    /// Send a POST request.
    #[inline]
    pub fn post(ruby: &Ruby, rb_self: &Self, args: &[Value]) -> Result<Response, magnus::Error> {
        rb_self.execute(ruby, Method::POST, args)
    }

    /// Send a PUT request.
    #[inline]
    pub fn put(ruby: &Ruby, rb_self: &Self, args: &[Value]) -> Result<Response, magnus::Error> {
        rb_self.execute(ruby, Method::PUT, args)
    }

    /// Send a DELETE request.
    #[inline]
    pub fn delete(ruby: &Ruby, rb_self: &Self, args: &[Value]) -> Result<Response, magnus::Error> {
        rb_self.execute(ruby, Method::DELETE, args)
    }

    /// Send a HEAD request.
    #[inline]
    pub fn head(ruby: &Ruby, rb_self: &Self, args: &[Value]) -> Result<Response, magnus::Error> {
        rb_self.execute(ruby, Method::HEAD, args)
    }

    /// Send an OPTIONS request.
    #[inline]
    pub fn options(ruby: &Ruby, rb_self: &Self, args: &[Value]) -> Result<Response, magnus::Error> {
        rb_self.execute(ruby, Method::OPTIONS, args)
    }

    /// Send a TRACE request.
    #[inline]
    pub fn trace(ruby: &Ruby, rb_self: &Self, args: &[Value]) -> Result<Response, magnus::Error> {
        rb_self.execute(ruby, Method::TRACE, args)
    }

    /// Send a PATCH request.
    #[inline]
    pub fn patch(ruby: &Ruby, rb_self: &Self, args: &[Value]) -> Result<Response, magnus::Error> {
        rb_self.execute(ruby, Method::PATCH, args)
    }
}

pub fn include(ruby: &Ruby, gem_module: &RModule) -> Result<(), magnus::Error> {
    let client_class = gem_module.define_class("Client", ruby.class_object())?;
    client_class.define_singleton_method("new", function!(Client::new, -1))?;
    client_class.define_method("request", method!(Client::request, -1))?;
    client_class.define_method("get", method!(Client::get, -1))?;
    client_class.define_method("post", method!(Client::post, -1))?;
    client_class.define_method("put", method!(Client::put, -1))?;
    client_class.define_method("delete", method!(Client::delete, -1))?;
    client_class.define_method("head", method!(Client::head, -1))?;
    client_class.define_method("options", method!(Client::options, -1))?;
    client_class.define_method("trace", method!(Client::trace, -1))?;
    client_class.define_method("patch", method!(Client::patch, -1))?;

    resp::include(ruby, gem_module)?;
    body::include(ruby, gem_module)?;
    Ok(())
}
