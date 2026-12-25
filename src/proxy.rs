//! Reusable proxy rules for clients and individual requests.

use ::serde::Deserialize;
use bytes::Bytes;
use magnus::{
    Error, Object, RHash, RModule, Ruby, TryConvert, TypedData, Value, function,
    scan_args::scan_args, value::ReprValue,
};

use crate::{
    RModuleExt,
    error::wreq_error,
    header::{HeaderValue, Headers},
    options::{NativeOption, Options},
};

/// A proxy rule owns its configuration and contains no live connections.
#[derive(Clone)]
#[magnus::wrap(class = "Wreq::Proxy", free_immediately, size)]
pub struct Proxy(pub wreq::Proxy);

/// Keyword options shared by the three URL-based proxy constructors.
#[derive(Deserialize)]
struct Builder {
    username: Option<String>,
    password: Option<String>,
    #[serde(default)]
    custom_http_auth: NativeOption<HeaderValue>,
    #[serde(default)]
    custom_http_headers: NativeOption<Headers>,
    exclusion: Option<String>,
}

// ===== impl Builder =====

impl Builder {
    /// Validate proxy credentials before converting the Ruby header values.
    ///
    /// # Errors
    ///
    /// Returns `ArgumentError` for unknown or duplicate options, incomplete
    /// credentials or conflicting authentication methods. Ordinary conversion
    /// errors retain their Ruby class and include the option name.
    fn from_options(options: &Options<'_>) -> Result<Self, Error> {
        let mut builder = options.validate_keys::<Self>()?.deserialize::<Self>()?;

        options
            .validator()
            .require_pair(
                (stringify!(username), builder.username.is_some()),
                (stringify!(password), builder.password.is_some()),
            )
            .reject_conflicts([
                (stringify!(username), builder.username.is_some()),
                (
                    stringify!(custom_http_auth),
                    options.is_non_nil(stringify!(custom_http_auth)),
                ),
            ])
            .finish()?;

        extract_native_option!(options, builder, custom_http_auth);
        extract_native_option!(options, builder, custom_http_headers);
        Ok(builder)
    }
}

// ===== impl Proxy =====

impl Proxy {
    /// Match both HTTP and HTTPS destinations.
    ///
    /// # Errors
    ///
    /// Propagates the errors from [`Self::build`].
    fn all(ruby: &Ruby, args: &[Value]) -> Result<Self, Error> {
        Self::build(ruby, args, wreq::Proxy::all)
    }

    /// Match HTTP destinations only.
    ///
    /// # Errors
    ///
    /// Propagates the errors from [`Self::build`].
    fn http(ruby: &Ruby, args: &[Value]) -> Result<Self, Error> {
        Self::build(ruby, args, wreq::Proxy::http)
    }

    /// Match HTTPS destinations only.
    ///
    /// # Errors
    ///
    /// Propagates the errors from [`Self::build`].
    fn https(ruby: &Ruby, args: &[Value]) -> Result<Self, Error> {
        Self::build(ruby, args, wreq::Proxy::https)
    }

    /// Connect through a Unix domain socket.
    ///
    /// # Errors
    ///
    /// Magnus converts the Ruby path before this call. Proxy construction
    /// failures are mapped to Ruby exceptions by [`wreq_error`].
    #[cfg(unix)]
    fn unix(ruby: &Ruby, path: std::path::PathBuf) -> Result<Self, Error> {
        wreq::Proxy::unix(path)
            .map(Self)
            .map_err(|error| wreq_error(ruby, error))
    }

    /// Build a rule for the selected destination schemes while holding the GVL.
    ///
    /// # Errors
    ///
    /// Returns Ruby argument or conversion errors for invalid options and
    /// `Wreq::BuilderError` for malformed proxy URLs or header values.
    /// Invalid UTF-8 in the URL raises `Wreq::DecodingError`. Ruby interrupts
    /// and non-local jumps during header conversion propagate unchanged.
    fn build(
        ruby: &Ruby,
        args: &[Value],
        constructor: fn(Vec<u8>) -> wreq::Result<wreq::Proxy>,
    ) -> Result<Self, Error> {
        let args = scan_args::<(Bytes,), (), (), (), RHash, ()>(args)?;
        let (url,) = args.required;
        let mut builder = Builder::from_options(&Options::new(ruby, args.keywords))?;

        let mut proxy = constructor(url.into()).map_err(|error| wreq_error(ruby, error))?;
        if let (Some(username), Some(password)) = (builder.username, builder.password) {
            proxy = proxy.basic_auth(&username, &password);
        }
        if let Some(HeaderValue(mut auth)) = builder.custom_http_auth.take() {
            auth.set_sensitive(true);
            proxy = proxy.custom_http_auth(auth);
        }
        apply_option!(
            set_if_some_into_inner,
            proxy,
            builder.custom_http_headers,
            custom_http_headers
        );
        if let Some(exclusion) = builder.exclusion {
            proxy = proxy.no_proxy(wreq::NoProxy::from_string(&exclusion));
        }
        Ok(Self(proxy))
    }
}

impl TryConvert for Proxy {
    fn try_convert(value: Value) -> Result<Self, Error> {
        let ruby = Ruby::get_with(value);
        if value.is_kind_of(Self::class(&ruby)) {
            return <&Self>::try_convert(value).cloned();
        }

        // Keep the original String and #to_str conversion for proxy: URLs.
        let url = Bytes::try_convert(value)?;
        wreq::Proxy::all(url.as_ref())
            .map(Self)
            .map_err(|error| wreq_error(&ruby, error))
    }
}

/// Register `Wreq::Proxy` and its constructors with Ruby.
///
/// # Errors
///
/// Returns the Ruby exception if class or method registration fails.
pub fn include(gem_module: &RModule) -> Result<(), Error> {
    let proxy = gem_module.define_wrapped_class::<Proxy>("Proxy")?;
    proxy.define_singleton_method("all", function!(Proxy::all, -1))?;
    proxy.define_singleton_method("http", function!(Proxy::http, -1))?;
    proxy.define_singleton_method("https", function!(Proxy::https, -1))?;
    #[cfg(unix)]
    proxy.define_singleton_method("unix", function!(Proxy::unix, 1))?;
    Ok(())
}
