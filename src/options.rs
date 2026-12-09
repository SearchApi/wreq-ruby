//! Ruby option parsing for Client, requests, cookies and emulation.
//!
//! Declare an `Option<T>` field once. The derive uses its Rust name for both
//! String and Symbol keys, diagnostics and conflict checks. Ordinary fields
//! use [`FromRubyOption`]. See the template below for exceptional fields.
//! Key validation precedes conversion, and consuming values are converted last.

use std::{borrow::Cow, net::IpAddr, path::PathBuf};

use magnus::{
    Error, Integer, RHash, RString, Ruby, Symbol, TryConvert, TypedData, Value,
    typed_data::Obj,
    value::{Qfalse, Qtrue},
};
pub(crate) use serde_magnus::options::deserialize_option;
use wreq::Proxy;

use crate::{
    client::body::{Body, json::Json},
    cookie::Cookies,
    emulate::Emulation,
    error::{argument_error, option_value_error, type_error, wreq_error},
    header::{Headers, OrigHeaders, UserAgent},
    http::Version,
};

/// Convert a Ruby option value into a typed Rust value.
///
/// Implementations return the raw Ruby conversion error; callers wrap ordinary
/// failures with [`option_value_error`] to attach the option name while
/// preserving non-`StandardError` control-flow exceptions.
pub(crate) trait FromRubyOption: Sized {
    /// Convert `value` into `Self` using `ruby`.
    ///
    /// # Errors
    ///
    /// Returns the matching Ruby conversion error (`TypeError`, `ArgumentError`,
    /// `Wreq::BuilderError`, etc.) when `value` is invalid.
    fn from_ruby_option(ruby: &Ruby, value: Value) -> Result<Self, Error>;
}

/// A field name and its effective value. The generated accessor applies the
/// field's nil policy once for both conflict checks and conversion.
pub(crate) struct RawOption {
    pub(crate) name: &'static str,
    pub(crate) value: Option<Value>,
}

impl RawOption {
    /// Return the field name if it participates in a presence-based conflict.
    pub(crate) fn supplied(self) -> Option<&'static str> {
        self.value.map(|_| self.name)
    }

    /// Boolean switches conflict only when explicitly enabled.
    pub(crate) fn enabled(self) -> Option<&'static str> {
        self.value.and_then(Qtrue::from_value).map(|_| self.name)
    }
}

/// Convert only supplied fields, preserving the exception class and option name.
///
/// # Errors
///
/// Propagates the field's contextualized Ruby conversion error.
#[inline]
pub(crate) fn convert<T: FromRubyOption>(
    ruby: &Ruby,
    name: &str,
    value: Value,
) -> Result<T, Error> {
    T::from_ruby_option(ruby, value).map_err(|err| option_value_error(name, err))
}

// ===== FromRubyOption implementations =====

impl FromRubyOption for bool {
    #[inline]
    fn from_ruby_option(ruby: &Ruby, value: Value) -> Result<Self, Error> {
        if Qtrue::from_value(value).is_some() {
            Ok(true)
        } else if Qfalse::from_value(value).is_some() {
            Ok(false)
        } else {
            Err(type_error(ruby, "expected a boolean"))
        }
    }
}

macro_rules! impl_from_ruby_uint {
    ($($ty:ty => $method:ident),+ $(,)?) => {
        $(
            impl FromRubyOption for $ty {
                #[inline]
                fn from_ruby_option(ruby: &Ruby, value: Value) -> Result<Self, Error> {
                    let Some(int) = Integer::from_value(value) else {
                        return Err(type_error(ruby, "expected an Integer"));
                    };
                    int.$method().map_err(|err| {
                        if err.is_kind_of(ruby.exception_range_error()) {
                            argument_error(ruby, err.to_string())
                        } else {
                            err
                        }
                    })
                }
            }
        )+
    };
}

impl_from_ruby_uint!(
    u32 => to_u32,
    u64 => to_u64,
    usize => to_usize,
);

impl FromRubyOption for String {
    #[inline]
    fn from_ruby_option(ruby: &Ruby, value: Value) -> Result<Self, Error> {
        option_text(ruby, value, "expected a String or Symbol").map(Cow::into_owned)
    }
}

impl FromRubyOption for IpAddr {
    #[inline]
    fn from_ruby_option(ruby: &Ruby, value: Value) -> Result<Self, Error> {
        let text = option_text(ruby, value, "expected a String or Symbol")?;
        text.parse::<IpAddr>()
            .map_err(|err| argument_error(ruby, err.to_string()))
    }
}

impl FromRubyOption for Proxy {
    #[inline]
    fn from_ruby_option(ruby: &Ruby, value: Value) -> Result<Self, Error> {
        let proxy = RString::try_convert(value)?;
        Proxy::all(proxy.to_bytes().as_ref()).map_err(|err| wreq_error(ruby, err))
    }
}

impl FromRubyOption for Emulation {
    #[inline]
    fn from_ruby_option(_ruby: &Ruby, value: Value) -> Result<Self, Error> {
        Obj::<Emulation>::try_convert(value).map(|emulation| (*emulation).clone())
    }
}

impl<T: TypedData> FromRubyOption for Obj<T> {
    #[inline]
    fn from_ruby_option(_ruby: &Ruby, value: Value) -> Result<Self, Error> {
        Obj::<T>::try_convert(value)
    }
}

macro_rules! impl_from_ruby_try_convert {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl FromRubyOption for $ty {
                #[inline]
                fn from_ruby_option(_ruby: &Ruby, value: Value) -> Result<Self, Error> {
                    <$ty as TryConvert>::try_convert(value)
                }
            }
        )+
    };
}

impl_from_ruby_try_convert!(
    i64,
    PathBuf,
    Version,
    Headers,
    OrigHeaders,
    UserAgent,
    Cookies,
    Json,
    Body,
);

// ===== Option hash helpers =====

/// Parse zero or one Ruby options Hash without copying it.
///
/// # Errors
///
/// Returns `ArgumentError` for extra positional arguments and `TypeError`
/// when the single argument is not a Hash.
pub(crate) fn parse_optional_hash_args(
    ruby: &Ruby,
    args: &[Value],
    owner: &str,
) -> Result<Option<RHash>, Error> {
    magnus::scan_args::scan_args::<(), (Option<Value>,), (), (), (), ()>(args)?
        .optional
        .0
        .map(|value| {
            RHash::from_value(value)
                .ok_or_else(|| type_error(ruby, format!("{owner} options must be a Hash")))
        })
        .transpose()
}

/// Keys and string-valued options accept the same two Ruby types, without
/// invoking user-defined coercions. Symbol names can usually stay borrowed.
#[inline]
pub(crate) fn option_text(
    ruby: &Ruby,
    value: Value,
    expected: &'static str,
) -> Result<Cow<'static, str>, Error> {
    if let Some(symbol) = Symbol::from_value(value) {
        return symbol.name();
    }
    if let Some(string) = RString::from_value(value) {
        return string.to_string().map(Cow::Owned);
    }
    Err(type_error(ruby, expected))
}

/// Collect unknown option names in insertion order without allocating on valid hashes.
#[derive(Default)]
pub(crate) struct UnknownKeys(Vec<String>);

impl UnknownKeys {
    /// Record an unknown key name if it has not been recorded yet.
    pub(crate) fn push_unique(&mut self, name: &str) {
        if !self.0.iter().any(|existing| existing == name) {
            self.0.push(name.to_owned());
        }
    }

    /// Return `ArgumentError` listing every unknown option name if any were seen.
    ///
    /// # Errors
    ///
    /// Returns `ArgumentError` when at least one unknown key was collected.
    pub(crate) fn finish(self, ruby: &Ruby) -> Result<(), Error> {
        if self.0.is_empty() {
            return Ok(());
        }

        let label = if self.0.len() == 1 {
            "unknown option:"
        } else {
            "unknown options:"
        };
        let mut message = String::from(label);
        for (index, name) in self.0.iter().enumerate() {
            if index > 0 {
                message.push(',');
            }
            message.push_str(" :");
            message.push_str(name);
        }
        Err(argument_error(ruby, message))
    }
}

/// # Errors
///
/// Report conflicting fields in declaration order, without exposing their values.
pub(crate) fn reject_conflicts<const N: usize>(
    ruby: &Ruby,
    options: [Option<&str>; N],
) -> Result<(), Error> {
    if options.iter().filter(|name| name.is_some()).count() < 2 {
        return Ok(());
    }

    let mut message = String::from("mutually exclusive options: ");
    for (i, name) in options.into_iter().flatten().enumerate() {
        if i > 0 {
            message.push_str(", ");
        }
        message.push(':');
        message.push_str(name);
    }
    Err(argument_error(ruby, message))
}

/// Reference both fields directly so a rename also updates the diagnostic.
macro_rules! require_enabled {
    ($ruby:expr, $opts:ident, $field:ident => $flag:ident) => {
        if $opts.$field.is_some() && $opts.$flag != Some(true) {
            Err($crate::error::argument_error(
                $ruby,
                concat!(
                    "option :",
                    stringify!($field),
                    " requires :",
                    stringify!($flag),
                    " to be true"
                ),
            ))
        } else {
            Ok(())
        }
    };
}

pub(crate) use require_enabled;

/// Build `ArgumentError` for a duplicate option key.
#[cold]
pub(crate) fn duplicate_option_error(ruby: &Ruby, name: &str) -> Error {
    argument_error(ruby, format!("duplicate option: :{name}"))
}

/// Build `ArgumentError` for a platform-unsupported option key.
#[cold]
pub(crate) fn unsupported_option_error(ruby: &Ruby, name: &str) -> Error {
    argument_error(
        ruby,
        format!("option :{name} is not supported on this platform"),
    )
}

// ===== derive-deftly template =====

derive_deftly::define_derive_deftly! {
    /// Derive a single-pass parser for structs of `Option<T>` fields.
    /// `present` retains explicit nil (JSON null), `serde` preserves nested error
    /// paths, `supported` checks platform support and `defer` delays consumption
    /// until validation succeeds.
    RubyOptions for struct:

    #[derive(Default)]
    struct $< $tname Raw > {
        $( $fname: Option<magnus::Value>, )
    }

    impl $< $tname Raw > {
        $(
            #[inline]
            fn $fname(&self) -> $crate::options::RawOption {
                $crate::options::RawOption {
                    name: stringify!($fname),
                    value: ${if fmeta(option(present)) {
                        self.$fname
                    } else {
                        self.$fname.filter(|v| !magnus::value::ReprValue::is_nil(*v))
                    }},
                }
            }
        )
    }

    ${define CONVERT {
        let field = raw.$fname();
        if let Some(value) = field.value {
            parsed.$fname = Some(${if fmeta(option(serde)) {
                $crate::options::deserialize_option(ruby, field.name, value)?
            } else {
                $crate::options::convert(ruby, field.name, value)?
            }});
        }
    }}

    impl $ttype {
        /// Parse a hash that does not need additional validation rules.
        ///
        /// # Errors
        ///
        /// Returns option key, platform or value errors from `parse_ruby_hash`.
        #[allow(dead_code)]
        pub(crate) fn from_ruby_hash(
            ruby: &magnus::Ruby,
            hash: magnus::RHash,
        ) -> Result<Self, magnus::Error> {
            Self::parse_ruby_hash(ruby, hash, |_| Ok(()), |_| Ok(()))
        }

        /// # Errors
        ///
        /// Check keys and conflicts before conversion, and dependencies before
        /// taking ownership of deferred inputs such as a body sender.
        fn parse_ruby_hash(
            ruby: &magnus::Ruby,
            hash: magnus::RHash,
            validate_raw: impl FnOnce(&$< $tname Raw >) -> Result<(), magnus::Error>,
            validate_parsed: impl FnOnce(&Self) -> Result<(), magnus::Error>,
        ) -> Result<Self, magnus::Error> {
            use magnus::r_hash::ForEach;

            if hash.is_empty() {
                return Ok(Self::default());
            }

            let mut raw = $< $tname Raw >::default();
            let mut unknown = $crate::options::UnknownKeys::default();
            hash.foreach(|key: magnus::Value, value: magnus::Value| {
                let name = $crate::options::option_text(ruby, key, "option keys must be Symbols or Strings")?;
                let slot = match name.as_ref() {
                    $( stringify!($fname) => &mut raw.$fname, )
                    other => {
                        unknown.push_unique(other);
                        return Ok(ForEach::Continue);
                    }
                };
                // Keep nil until duplicate detection has seen every spelling.
                if slot.replace(value).is_some() {
                    return Err($crate::options::duplicate_option_error(ruby, &name));
                }
                Ok(ForEach::Continue)
            })?;
            unknown.finish(ruby)?;

            $(
                ${when fmeta(option(supported))}
                if let (false, Some(name)) = (
                    ${fmeta(option(supported)) as path}, raw.$fname().supplied()
                ) {
                    return Err($crate::options::unsupported_option_error(ruby, name));
                }
            )
            validate_raw(&raw)?;

            let mut parsed = Self::default();
            ${for fields { ${when not(fmeta(option(defer)))} $CONVERT }}
            validate_parsed(&parsed)?;
            ${for fields { ${when fmeta(option(defer))} $CONVERT }}
            Ok(parsed)
        }
    }
}

#[allow(clippy::single_component_path_imports)]
pub(crate) use derive_deftly_template_RubyOptions;
