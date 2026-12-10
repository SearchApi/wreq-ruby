//! `RubyArgs` parses a Ruby options Hash into a struct of named `Option<T>` fields.
//! An empty Hash returns `Self::default()`, so every field should default to
//! `None`. A nonempty Hash is scanned once, with one slot per Rust field name.
//!
//! # Examples
//!
//! ## Add a request option
//!
//! The request's `gzip` field accepts both `:gzip` and `"gzip"`. Passing both
//! keys raises a duplicate-option error, even when the first value is `nil`.
//! This example uses the same private macros as `client/req.rs`.
//!
//! ```rust,ignore
//! use crate::args::derive_deftly_template_RubyArgs;
//! use derive_deftly::Deftly;
//! use magnus::{Error, RHash, Ruby};
//!
//! #[derive(Default, Deftly)]
//! #[derive_deftly(RubyArgs)]
//! struct Compression {
//!     gzip: Option<bool>,
//! }
//!
//! fn configure(
//!     ruby: &Ruby,
//!     hash: RHash,
//!     mut builder: wreq::RequestBuilder,
//! ) -> Result<wreq::RequestBuilder, Error> {
//!     let opts = Compression::from_ruby_hash(ruby, hash)?;
//!     apply_option!(builder, opts.gzip);
//!     Ok(builder)
//! }
//! ```
//!
//! Omitting `gzip` leaves the native setting alone. Passing `gzip: false`
//! calls the setter with `false`. For a new value type, implement
//! [`FromRubyArg`](super::FromRubyArg) or use `serde` as described below.
//! Put request setters in `Builder::apply_to` and client-wide setters in
//! `Client::build`, in the order wreq should receive them. Both builders use
//! `#[deny(dead_code)]` to catch fields that are parsed but never read.
//! Document request options in both `lib/wreq.rb` and `lib/wreq_ruby/client.rb`.
//!
//! ## Check conflicting options before taking a request body
//!
//! A caller can pass a body or JSON. An explicit `json: nil` counts as JSON
//! null, so it conflicts with a supplied body. Checking the two raw fields
//! first leaves a `BodySender` available for another request if validation fails.
//!
//! ```rust,ignore
//! use crate::args::{derive_deftly_template_RubyArgs, reject_conflicts};
//! use crate::client::body::{Body, json::Json};
//! use derive_deftly::Deftly;
//! use magnus::{Error, RHash, Ruby};
//!
//! #[derive(Default, Deftly)]
//! #[derive_deftly(RubyArgs)]
//! struct Payload {
//!     #[deftly(arg(present, defer))]
//!     json: Option<Json>,
//!     #[deftly(arg(consume, with = "Body::from_option"))]
//!     body: Option<Body>,
//! }
//!
//! impl Payload {
//!     fn from_hash(ruby: &Ruby, hash: RHash) -> Result<Self, Error> {
//!         Self::parse_ruby_hash(
//!             ruby,
//!             hash,
//!             |raw| reject_conflicts(ruby, [raw.body().supplied(), raw.json().supplied()]),
//!             |_| Ok(()),
//!         )
//!     }
//! }
//! ```
//!
//! # Field attributes
//!
//! Write attributes inside `#[deftly(arg(...))]`. A plain field needs none.
//!
//! - `present` passes an explicit `nil` to the converter. By default `nil` acts
//!   like an omitted field. The request's `json` uses `present, defer` so
//!   `json: nil` sends JSON null.
//! - `serde` deserializes a structured value through Serde. For example,
//!   `query` retains the path to a nested conversion error.
//! - `with = "path"` calls a converter with `(&Ruby, &str, Value)` and propagates
//!   its errors directly. The body converter labels its own errors and preserves
//!   exceptions raised by the caller's `to_str`.
//! - `supported = "SUPPORTS_INTERFACE"` checks a boolean at the given Rust path
//!   before converting a supplied value. Guard the platform-specific setter
//!   separately, as `Builder::apply_to` does for `interface`.
//! - `requires_enabled = "allow_redirects"` requires the named `Option<bool>` to
//!   be `Some(true)` when the dependent field is set. Put it on that field, such
//!   as `max_redirects`. Both fields must be converted in the ordinary phase.
//! - `defer` runs conversion after option validation. Converting `headers` may
//!   invoke Ruby's `to_a`, so a redirect error must be reported first.
//!   Use `defer(first)` or `defer(last)` when a field must precede or follow
//!   the other deferred fields. Client converts CA paths before headers.
//!   It reads the certificate files during `Client::build`, after parsing succeeds.
//!   Request converts JSON before calling the proxy's `to_str`.
//! - `consume` runs an ownership-taking conversion last. Converting a
//!   `BodySender` takes its receiver once. Ruby can still push data or close
//!   the sender. Use only one of `defer` and `consume` on a field.
//!
//! # Validation and error order
//!
//! Cookie and Emulation use `from_ruby_hash(ruby, hash)`. For cross-field
//! conflicts, `parse_ruby_hash(ruby, hash, before_values, after_values)` exposes
//! the raw fields to both callbacks. `supplied()` follows the field's `nil`
//! policy, so `body: nil` is absent and `json: nil` is supplied. Use
//! `raw.flag().enabled()` to check for an explicit Ruby `true`.
//!
//! 1. Scan keys, check platform support, then run `before_values`. Request checks
//!    mutually exclusive body formats and authentication options here.
//! 2. Convert ordinary fields in Ruby Hash insertion order, run `after_values`,
//!    then check `requires_enabled`. When two ordinary values are invalid, the
//!    caller sees the error for the one they supplied first.
//!    Client checks HTTP, proxy and CA conflicts here so a bad scalar value
//!    such as `timeout: "slow"` is reported first.
//! 3. Convert `defer(first)`, `defer`, `defer(last)`, then `consume` fields.
//!    Fields in the same group follow declaration order.
//!    Construct the typed struct after validation so the checks themselves
//!    cannot count as reads of fields that still need a native setter.
//!
//! When changing these phases, exercise competing errors and sender ownership.
//! Examples are in `test/option_validation_test.rb`.

derive_deftly::define_derive_deftly! {
    /// Derive a single-pass parser for structs of `Option<T>` fields.
    RubyArgs for struct:

    #[derive(Default)]
    struct $< $tname Raw > {
        $( $fname: Option<magnus::Value>, )
    }

    impl $crate::args::fields::Fields for $< $tname Raw > {
        #[inline]
        fn slot(&mut self, name: &str) -> Option<(usize, &mut Option<magnus::Value>)> {
            match name {
                $( stringify!($fname) => Some(($findex, &mut self.$fname)), )
                _ => None,
            }
        }
    }

    impl $< $tname Raw > {
        $(
            #[inline]
            fn $fname(&self) -> $crate::args::fields::Field {
                $crate::args::fields::Field::new(
                    stringify!($fname),
                    ${if fmeta(arg(present)) {
                        self.$fname
                    } else {
                        self.$fname.filter(|v| !magnus::value::ReprValue::is_nil(*v))
                    }},
                )
            }
        )
    }

    ${define PARSED $< parsed_ $fname >}
    ${define REQUIRED_FLAG $< ${fmeta(arg(requires_enabled)) as ident} >}
    ${defcond ORDINARY not(any(fmeta(arg(defer)), fmeta(arg(consume))))}
    ${defcond FIRST fmeta(arg(defer(first)))}
    ${defcond LAST fmeta(arg(defer(last)))}
    ${define CONVERT {
        if let Some((name, value)) = raw.$fname().into_parts() {
            Some(${select1 fmeta(arg(with)) {
                ${fmeta(arg(with)) as path}(ruby, name, value)?
            } else if fmeta(arg(serde)) {
                ::serde_magnus::options::deserialize_option(ruby, name, value)?
            } else {
                $crate::args::fields::convert(ruby, name, value)?
            }})
        } else {
            None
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
        /// Check keys and raw conflicts before ordinary values, then validate
        /// option relationships before native conversions can call into Ruby.
        fn parse_ruby_hash(
            ruby: &magnus::Ruby,
            hash: magnus::RHash,
            before_values: impl FnOnce(&$< $tname Raw >) -> Result<(), magnus::Error>,
            after_values: impl FnOnce(&$< $tname Raw >) -> Result<(), magnus::Error>,
        ) -> Result<Self, magnus::Error> {
            use $crate::args::fields::Fields as _;

            if hash.is_empty() {
                return Ok(Self::default());
            }

            let mut raw = $< $tname Raw >::default();
            let mut order = [0; [$( stringify!($fname), )].len()];
            let supplied = raw.scan(ruby, hash, &mut order)?;
            $(
                ${when fmeta(arg(supported))}
                raw.$fname().check_supported(ruby, ${fmeta(arg(supported)) as path})?;
            )
            before_values(&raw)?;

            // Validate locals so only the application step reads the finished builder's fields.
            ${for fields { ${when ORDINARY} let mut $PARSED: $ftype = None; }}
            for &index in supplied {
                match index {
                    ${for fields { ${when ORDINARY} $findex => { $PARSED = $CONVERT; } }}
                    _ => {}
                }
            }
            after_values(&raw)?;
            $(
                ${when fmeta(arg(requires_enabled))}
                if $PARSED.is_some() && $< parsed_ $REQUIRED_FLAG > != Some(true) {
                    return Err($crate::error::argument_error(
                        ruby,
                        format!(
                            "option :{} requires :{} to be true",
                            stringify!($fname), stringify!($REQUIRED_FLAG),
                        ),
                    ));
                }
            )
            // Each deferred or consuming field must be assigned exactly once.
            ${for fields { ${when not(ORDINARY)} let $PARSED: $ftype; }}
            ${for fields { ${when FIRST} $PARSED = $CONVERT; }}
            ${for fields { ${when all(fmeta(arg(defer)), not(any(FIRST, LAST)))} $PARSED = $CONVERT; }}
            ${for fields { ${when LAST} $PARSED = $CONVERT; }}
            ${for fields { ${when fmeta(arg(consume))} $PARSED = $CONVERT; }}
            Ok(Self { $( $fname: $PARSED, ) })
        }
    }
}

#[allow(clippy::single_component_path_imports)]
pub(crate) use derive_deftly_template_RubyArgs;
