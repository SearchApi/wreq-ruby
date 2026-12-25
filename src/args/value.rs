use std::{borrow::Cow, net::IpAddr, path::PathBuf};

use magnus::{
    Error, Integer, RBignum, RString, Ruby, Symbol, TryConvert, TypedData, Value,
    typed_data::Obj,
    value::{Qfalse, Qtrue},
};
use wreq::Proxy;

use crate::{
    client::body::{Body, json::Json},
    cookie::Cookies,
    emulate::Emulation,
    error::{argument_error, type_error, wreq_error},
    header::{Headers, OrigHeaders, UserAgent},
    http::Version,
};

/// Convert a Ruby argument into a typed Rust value.
///
/// Implementations return the raw Ruby conversion error. By default, callers wrap ordinary
/// failures with [`crate::error::arg_value_error`] to attach the option name while
/// preserving non-`StandardError` control-flow exceptions.
pub(crate) trait FromRubyArg: Sized {
    /// Pass existing Ruby exception objects through unchanged. Errors created
    /// by the binding still receive the option name.
    const PRESERVE_RUBY_EXCEPTIONS: bool = false;

    /// Convert `value` into `Self` using `ruby`.
    ///
    /// # Errors
    ///
    /// Returns the matching Ruby conversion error (`TypeError`, `ArgumentError`,
    /// `Wreq::BuilderError`, etc.) when `value` is invalid.
    fn from_ruby_arg(ruby: &Ruby, value: Value) -> Result<Self, Error>;
}

/// Keys and string-valued options accept the same two Ruby types, without
/// invoking user-defined coercions. Symbol names can usually stay borrowed.
#[inline]
pub(super) fn text(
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

fn integer_error(ruby: &Ruby, err: Error) -> Error {
    if err.is_kind_of(ruby.exception_range_error()) {
        argument_error(ruby, err.to_string())
    } else {
        err
    }
}

#[inline]
fn scalar_text(
    ruby: &Ruby,
    value: Value,
    expected: &'static str,
) -> Result<Cow<'static, str>, Error> {
    text(ruby, value, expected).map_err(|text_error| {
        // The old scalar reader converted Bignums to i64 before rejecting their type; keys did not.
        if let Some(big) = RBignum::from_value(value)
            && let Err(err) = big.to_i64()
        {
            integer_error(ruby, err)
        } else {
            text_error
        }
    })
}

#[cold]
fn scalar_type_error(ruby: &Ruby, value: Value, expected: &'static str) -> Error {
    // A malformed String or Symbol fails to decode before the scalar type mismatch.
    match scalar_text(ruby, value, expected) {
        Ok(_) => type_error(ruby, expected),
        Err(err) => err,
    }
}

impl FromRubyArg for bool {
    #[inline]
    fn from_ruby_arg(ruby: &Ruby, value: Value) -> Result<Self, Error> {
        if Qtrue::from_value(value).is_some() {
            Ok(true)
        } else if Qfalse::from_value(value).is_some() {
            Ok(false)
        } else {
            Err(scalar_type_error(ruby, value, "expected a boolean"))
        }
    }
}

macro_rules! impl_from_ruby_uint {
    ($($ty:ty => $method:ident),+ $(,)?) => {
        $(
            impl FromRubyArg for $ty {
                #[inline]
                fn from_ruby_arg(ruby: &Ruby, value: Value) -> Result<Self, Error> {
                    let Some(int) = Integer::from_value(value) else {
                        return Err(scalar_type_error(ruby, value, "expected an Integer"));
                    };
                    int.$method().map_err(|err| integer_error(ruby, err))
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

impl FromRubyArg for String {
    #[inline]
    fn from_ruby_arg(ruby: &Ruby, value: Value) -> Result<Self, Error> {
        scalar_text(ruby, value, "expected a String or Symbol").map(Cow::into_owned)
    }
}

impl FromRubyArg for IpAddr {
    #[inline]
    fn from_ruby_arg(ruby: &Ruby, value: Value) -> Result<Self, Error> {
        let text = scalar_text(ruby, value, "expected a String or Symbol")?;
        text.parse::<IpAddr>()
            .map_err(|err| argument_error(ruby, err.to_string()))
    }
}

impl FromRubyArg for Proxy {
    #[inline]
    fn from_ruby_arg(ruby: &Ruby, value: Value) -> Result<Self, Error> {
        let proxy = RString::try_convert(value)?;
        Proxy::all(proxy.to_bytes().as_ref()).map_err(|err| wreq_error(ruby, err))
    }
}

impl FromRubyArg for Emulation {
    #[inline]
    fn from_ruby_arg(_ruby: &Ruby, value: Value) -> Result<Self, Error> {
        Obj::<Emulation>::try_convert(value).map(|emulation| (*emulation).clone())
    }
}

impl<T: TypedData> FromRubyArg for Obj<T> {
    #[inline]
    fn from_ruby_arg(_ruby: &Ruby, value: Value) -> Result<Self, Error> {
        Obj::<T>::try_convert(value)
    }
}

impl FromRubyArg for Body {
    const PRESERVE_RUBY_EXCEPTIONS: bool = true;

    fn from_ruby_arg(_ruby: &Ruby, value: Value) -> Result<Self, Error> {
        Self::try_convert(value)
    }
}

macro_rules! impl_from_ruby_try_convert {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl FromRubyArg for $ty {
                #[inline]
                fn from_ruby_arg(_ruby: &Ruby, value: Value) -> Result<Self, Error> {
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
);
