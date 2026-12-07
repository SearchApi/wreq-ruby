//! Declarative Ruby keyword-option parsing, validation, and type conversion.
//!
//! Option structs derive [`derive_deftly_template_RubyOptions`] to generate a
//! single-pass `RHash` parser directly from their field definitions:
//!
//! 1. Scan only the keys present in the Ruby Hash (`O(k)`), rejecting non-Symbol/String
//!    keys, duplicates, and unknown keys before reading any values.
//! 2. Enforce platform support annotations and pre-conversion conflict rules.
//! 3. Convert present fields through [`FromRubyOption`] (or `serde_magnus` when
//!    marked `#[deftly(option(serde))]`), contextualizing errors with the option name.
//! 4. Run post-conversion dependency checks before converting deferred consuming
//!    options marked `#[deftly(option(defer))]` (such as `body: Wreq::BodySender`).

use std::{net::IpAddr, path::PathBuf};

use ::serde::de::DeserializeOwned;
use magnus::{
    Error, Integer, RHash, RString, Ruby, Symbol, TryConvert, TypedData, Value,
    typed_data::Obj,
    value::{Qfalse, Qtrue, ReprValue},
};
use wreq::Proxy;

use crate::{
    client::body::{Body, json::Json},
    cookie::Cookies,
    emulate::Emulation,
    error::{argument_error, option_value_error, type_error, wreq_error},
    header::{Headers, OrigHeaders, UserAgent},
    http::Version,
};

/// Convert a non-nil Ruby option value into a typed Rust value.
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

/// Assign a converted Ruby value into an `Option<T>` field slot.
pub(crate) trait OptionSlot {
    /// Assign `value` unless it is Ruby `nil`.
    ///
    /// # Errors
    ///
    /// Returns any conversion error wrapped with `:name`.
    fn assign_option(&mut self, ruby: &Ruby, name: &str, value: Value) -> Result<(), Error>;

    /// Assign `value` including Ruby `nil` (for options where `nil` is meaningful,
    /// such as `json: nil` -> JSON `null`).
    ///
    /// # Errors
    ///
    /// Returns any conversion error wrapped with `:name`.
    fn assign_option_present(&mut self, ruby: &Ruby, name: &str, value: Value)
    -> Result<(), Error>;
}

impl<T: FromRubyOption> OptionSlot for Option<T> {
    #[inline]
    fn assign_option(&mut self, ruby: &Ruby, name: &str, value: Value) -> Result<(), Error> {
        if value.is_nil() {
            return Ok(());
        }
        let converted =
            T::from_ruby_option(ruby, value).map_err(|err| option_value_error(name, err))?;
        *self = Some(converted);
        Ok(())
    }

    #[inline]
    fn assign_option_present(
        &mut self,
        ruby: &Ruby,
        name: &str,
        value: Value,
    ) -> Result<(), Error> {
        let converted =
            T::from_ruby_option(ruby, value).map_err(|err| option_value_error(name, err))?;
        *self = Some(converted);
        Ok(())
    }
}

/// Assign a Serde-deserialized Ruby value into an `Option<T>` field slot.
///
/// # Errors
///
/// Returns `ArgumentError` for out-of-range numeric values or the contextualized
/// Ruby conversion error for `name`.
#[inline]
pub(crate) fn assign_serde_option<T: DeserializeOwned>(
    slot: &mut Option<T>,
    ruby: &Ruby,
    name: &str,
    value: Value,
) -> Result<(), Error> {
    if value.is_nil() {
        return Ok(());
    }
    let converted = serde_magnus::deserialize(ruby, value).map_err(|err| {
        if err.is_kind_of(ruby.exception_range_error()) {
            argument_error(ruby, format!("invalid value for :{name}: {err}"))
        } else {
            option_value_error(name, err)
        }
    })?;
    *slot = Some(converted);
    Ok(())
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
        let Some(rstr) = RString::from_value(value) else {
            return Err(type_error(ruby, "expected a String"));
        };
        rstr.to_string()
    }
}

impl FromRubyOption for IpAddr {
    #[inline]
    fn from_ruby_option(ruby: &Ruby, value: Value) -> Result<Self, Error> {
        let text = String::from_ruby_option(ruby, value)?;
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

/// Inspect a Ruby option Hash key as `&str`, rejecting non-Symbol/String keys.
///
/// # Errors
///
/// Returns `TypeError` when `key` is neither a Ruby Symbol nor String, or any
/// error returned by `f`.
#[inline]
pub(crate) fn with_option_key(
    ruby: &Ruby,
    key: Value,
    f: impl FnOnce(&str) -> Result<(), Error>,
) -> Result<(), Error> {
    if let Some(sym) = Symbol::from_value(key) {
        let name = sym.name()?;
        return f(&name);
    }
    if let Some(rstr) = RString::from_value(key) {
        let name = rstr.to_string()?;
        return f(&name);
    }
    Err(type_error(ruby, "option keys must be Symbols or Strings"))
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

/// A fluent collection of validation rules for one option hash.
///
/// Rules run in declaration order and later rules become no-ops after the
/// first failure, preserving a deterministic error priority without building
/// errors for successful rules.
#[must_use = "call Validator::finish to observe validation errors"]
pub(crate) struct Validator<'ruby> {
    ruby: &'ruby Ruby,
    error: Option<Error>,
}

impl<'ruby> Validator<'ruby> {
    /// Create an empty validation chain.
    #[inline]
    pub(crate) fn new(ruby: &'ruby Ruby) -> Self {
        Self { ruby, error: None }
    }

    /// Run one rule unless an earlier rule has already failed.
    #[inline]
    fn check(mut self, validate: impl FnOnce(&Ruby) -> Result<(), Error>) -> Self {
        if self.error.is_none() {
            self.error = validate(self.ruby).err();
        }
        self
    }

    /// Reject a group when more than one option has an effective value.
    pub(crate) fn reject_conflicts<const N: usize>(self, options: [(&str, bool); N]) -> Self {
        self.check(|ruby| {
            if options.iter().filter(|(_, present)| *present).count() < 2 {
                return Ok(());
            }

            let mut message = String::from("mutually exclusive options: ");
            let mut separator = "";
            for (name, present) in options {
                if present {
                    message.push_str(separator);
                    message.push(':');
                    message.push_str(name);
                    separator = ", ";
                }
            }

            Err(argument_error(ruby, message))
        })
    }

    /// Require a companion setting when an option is present.
    pub(crate) fn require_when_present(
        self,
        option: &str,
        present: bool,
        effective: bool,
        requirement: &str,
    ) -> Self {
        self.check(|ruby| {
            if !present || effective {
                Ok(())
            } else {
                Err(argument_error(
                    ruby,
                    format!("option :{option} requires {requirement}"),
                ))
            }
        })
    }

    /// Complete validation and return the first failed rule error, if any.
    ///
    /// # Errors
    ///
    /// Returns the error produced by the first failed rule.
    #[inline]
    pub(crate) fn finish(self) -> Result<(), Error> {
        self.error.map_or(Ok(()), Err)
    }
}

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
    /// Derive a single-pass Ruby Hash option parser for a struct whose fields are
    /// `Option<T>`.
    ///
    /// Supported field attributes under `#[deftly(option(...))]`:
    /// - `present`: pass `nil` through to conversion (e.g. `json: nil`).
    /// - `serde`: deserialize via `serde_magnus::deserialize` (e.g. `query`, `form`).
    /// - `supported = "CONST_PATH"`: reject non-nil values when `CONST_PATH` is false.
    /// - `defer`: convert after `validate_parsed` (e.g. consuming `body: BodySender`).
    /// - `skip`: exclude an internal field from Ruby keyword parsing.
    RubyOptions for struct:

    #[derive(Default)]
    struct $< $tname Raw > {
        $(
            ${when not(fmeta(option(skip)))}
            $fname: Option<magnus::Value>,
        )
    }

    #[allow(dead_code)]
    impl $< $tname Raw > {
        $(
            ${when not(fmeta(option(skip)))}
            #[inline]
            fn $< is_present_ $fname >(&self) -> bool {
                self.$fname.is_some()
            }

            #[inline]
            fn $< is_non_nil_ $fname >(&self) -> bool {
                use magnus::value::ReprValue;
                self.$fname.is_some_and(|value| !value.is_nil())
            }

            #[inline]
            fn $< is_true_ $fname >(&self) -> bool {
                self.$fname
                    .is_some_and(|value| magnus::value::Qtrue::from_value(value).is_some())
            }
        )
    }

    #[allow(dead_code)]
    impl $ttype {
        /// Parse and validate a Ruby options Hash without extra rule hooks.
        ///
        /// # Errors
        ///
        /// Returns `ArgumentError` for unknown, duplicate, or unsupported keys,
        /// `TypeError` for non-Symbol/String keys, or contextualized conversion errors.
        pub(crate) fn from_ruby_hash(
            ruby: &magnus::Ruby,
            hash: magnus::RHash,
        ) -> Result<Self, magnus::Error> {
            Self::parse_ruby_hash(ruby, hash, |_| Ok(()), |_| Ok(()))
        }

        /// Parse and validate a Ruby options Hash with pre- and post-conversion rule hooks.
        ///
        /// # Errors
        ///
        /// Returns `ArgumentError` for unknown, duplicate, unsupported, conflicting,
        /// or ineffective options, or contextualized conversion errors.
        fn parse_ruby_hash(
            ruby: &magnus::Ruby,
            hash: magnus::RHash,
            validate_raw: impl FnOnce(&$< $tname Raw >) -> Result<(), magnus::Error>,
            validate_parsed: impl FnOnce(&Self) -> Result<(), magnus::Error>,
        ) -> Result<Self, magnus::Error> {
            use magnus::r_hash::ForEach;
            use $crate::options::OptionSlot as _;

            if hash.is_empty() {
                return Ok(Self::default());
            }

            // Stage 1: single O(k) scan validating key types, duplicates, and unknown keys.
            let mut raw = $< $tname Raw >::default();
            let mut unknown = $crate::options::UnknownKeys::default();

            hash.foreach(|key: magnus::Value, value: magnus::Value| {
                $crate::options::with_option_key(ruby, key, |name| {
                    match name {
                        $(
                            ${when not(fmeta(option(skip)))}
                            stringify!($fname) => {
                                if raw.$fname.replace(value).is_some() {
                                    return Err($crate::options::duplicate_option_error(
                                        ruby,
                                        stringify!($fname),
                                    ));
                                }
                            }
                        )
                        other => unknown.push_unique(other),
                    }
                    Ok(())
                })?;
                Ok(ForEach::Continue)
            })?;

            unknown.finish(ruby)?;

            // Stage 2: platform-support guards and caller-supplied conflict rules.
            $(
                ${when all(not(fmeta(option(skip))), fmeta(option(supported)))}
                if !(${fmeta(option(supported)) as path})
                    && raw.$fname.is_some_and(|value| !magnus::value::ReprValue::is_nil(value))
                {
                    return Err($crate::options::unsupported_option_error(
                        ruby,
                        stringify!($fname),
                    ));
                }
            )

            validate_raw(&raw)?;

            // Stage 3: convert non-deferred present fields.
            let mut parsed = Self::default();
            $(
                ${when all(not(fmeta(option(skip))), not(fmeta(option(defer))))}
                if let Some(value) = raw.$fname {
                    ${if fmeta(option(serde)) {
                        $crate::options::assign_serde_option(
                            &mut parsed.$fname,
                            ruby,
                            stringify!($fname),
                            value,
                        )?;
                    } else if fmeta(option(present)) {
                        parsed.$fname.assign_option_present(
                            ruby,
                            stringify!($fname),
                            value,
                        )?;
                    } else {
                        parsed.$fname.assign_option(
                            ruby,
                            stringify!($fname),
                            value,
                        )?;
                    }}
                }
            )

            // Stage 4: post-conversion dependency rules (e.g. `:max_redirects`).
            validate_parsed(&parsed)?;

            // Stage 5: convert deferred consuming options (e.g. `:body` `BodySender`).
            $(
                ${when all(not(fmeta(option(skip))), fmeta(option(defer)))}
                if let Some(value) = raw.$fname {
                    ${if fmeta(option(serde)) {
                        $crate::options::assign_serde_option(
                            &mut parsed.$fname,
                            ruby,
                            stringify!($fname),
                            value,
                        )?;
                    } else if fmeta(option(present)) {
                        parsed.$fname.assign_option_present(
                            ruby,
                            stringify!($fname),
                            value,
                        )?;
                    } else {
                        parsed.$fname.assign_option(
                            ruby,
                            stringify!($fname),
                            value,
                        )?;
                    }}
                }
            )

            Ok(parsed)
        }
    }
}

#[allow(clippy::single_component_path_imports)]
pub(crate) use derive_deftly_template_RubyOptions;
