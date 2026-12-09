//! Parse Ruby arguments for clients, requests, cookies and emulation.
//!
//! Declare each `Option<T>` once. `RubyArgs` derives the String and Symbol key,
//! diagnostics and conflict checks from the field name. Implement [`FromRubyArg`]
//! for custom conversions. See the derive template for field attributes.

mod derive;
mod value;

pub(crate) mod fields;

pub(crate) use self::{derive::derive_deftly_template_RubyArgs, value::FromRubyArg};
use crate::error::{argument_error, type_error};
use magnus::{Error, RHash, Ruby, TypedData, Value};

/// Parse zero or one options Hash for the Ruby constructor of `T`.
///
/// # Errors
///
/// Returns `ArgumentError` for extra positional arguments and `TypeError`
/// when the single argument is not a Hash.
pub(crate) fn optional_hash<T: TypedData>(
    ruby: &Ruby,
    args: &[Value],
) -> Result<Option<RHash>, Error> {
    magnus::scan_args::scan_args::<(), (Option<Value>,), (), (), (), ()>(args)?
        .optional
        .0
        .map(|value| {
            RHash::from_value(value).ok_or_else(|| {
                let name = std::any::type_name::<T>();
                let owner = name
                    .rsplit("::")
                    .next()
                    .unwrap_or(name)
                    .to_ascii_lowercase();
                type_error(ruby, format!("{owner} options must be a Hash"))
            })
        })
        .transpose()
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
