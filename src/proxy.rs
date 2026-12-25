//! Reusable proxy rules for clients and individual requests.

use bytes::Bytes;
use magnus::{
    Error, Object, RHash, RModule, Ruby, TryConvert, TypedData, Value, function,
    scan_args::scan_args, value::ReprValue,
};
use serde::Deserialize;

use crate::{
    RModuleExt,
    error::{argument_error, wreq_error},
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

impl Proxy {
    fn all(ruby: &Ruby, args: &[Value]) -> Result<Self, Error> {
        Self::build(ruby, args, wreq::Proxy::all)
    }

    fn http(ruby: &Ruby, args: &[Value]) -> Result<Self, Error> {
        Self::build(ruby, args, wreq::Proxy::http)
    }

    fn https(ruby: &Ruby, args: &[Value]) -> Result<Self, Error> {
        Self::build(ruby, args, wreq::Proxy::https)
    }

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
        let options = Options::new(ruby, args.keywords);
        let mut builder = options
            .validate_keys::<Builder>()?
            .deserialize::<Builder>()?;

        if builder.username.is_some() != builder.password.is_some() {
            return Err(argument_error(
                ruby,
                "supply :username and :password together",
            ));
        }
        options
            .validator()
            .reject_conflicts([
                ("username", builder.username.is_some()),
                ("custom_http_auth", options.is_non_nil("custom_http_auth")),
            ])
            .finish()?;

        extract_native_option!(options, builder, custom_http_auth);
        extract_native_option!(options, builder, custom_http_headers);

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

pub fn include(gem_module: &RModule) -> Result<(), Error> {
    let proxy = gem_module.define_wrapped_class::<Proxy>("Proxy")?;
    proxy.define_singleton_method("all", function!(Proxy::all, -1))?;
    proxy.define_singleton_method("http", function!(Proxy::http, -1))?;
    proxy.define_singleton_method("https", function!(Proxy::https, -1))?;
    #[cfg(unix)]
    proxy.define_singleton_method("unix", function!(Proxy::unix, 1))?;
    Ok(())
}
