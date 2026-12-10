//! Support for generated argument parsers. Keep the original values until
//! every key has been checked, including nil supplied under both spellings.

use std::borrow::Cow;

use indexmap::IndexSet;
use magnus::{Error, RHash, Ruby, Value, error::ErrorType, r_hash::ForEach, value::Qtrue};

use super::{FromRubyArg, value};
use crate::error::{arg_value_error, argument_error};

pub(crate) trait Fields {
    fn slot(&mut self, name: &str) -> Option<(usize, &mut Option<Value>)>;

    #[inline]
    fn scan<'a>(
        &mut self,
        ruby: &Ruby,
        hash: RHash,
        order: &'a mut [usize],
    ) -> Result<&'a [usize], Error> {
        let mut unknown = IndexSet::new();
        let mut count = 0;
        hash.foreach(|key: Value, value: Value| {
            let name = value::text(ruby, key, "option keys must be Symbols or Strings")?;
            if let Some((index, slot)) = self.slot(&name) {
                if slot.replace(value).is_some() {
                    return Err(argument_error(ruby, format!("duplicate option: :{name}")));
                }
                // The caller reserves one entry per field. Each slot is recorded only once.
                order[count] = index;
                count += 1;
            } else {
                unknown.insert(name);
            }
            Ok(ForEach::Continue)
        })?;
        check_unknown_options(ruby, &unknown)?;
        Ok(&order[..count])
    }
}

/// A field name and its effective value. The generated accessor applies the
/// field's nil policy once for both conflict checks and conversion.
pub(crate) struct Field {
    name: &'static str,
    value: Option<Value>,
}

impl Field {
    #[inline]
    pub(crate) fn new(name: &'static str, value: Option<Value>) -> Self {
        Self { name, value }
    }

    /// Return the field name if it participates in a presence-based conflict.
    pub(crate) fn supplied(self) -> Option<&'static str> {
        self.value.map(|_| self.name)
    }

    /// Boolean switches conflict only when explicitly enabled.
    pub(crate) fn enabled(self) -> Option<&'static str> {
        self.value.and_then(Qtrue::from_value).map(|_| self.name)
    }

    pub(crate) fn check_supported(self, ruby: &Ruby, supported: bool) -> Result<(), Error> {
        if !supported && let Some(name) = self.supplied() {
            return Err(argument_error(
                ruby,
                format!("option :{name} is not supported on this platform"),
            ));
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn into_parts(self) -> Option<(&'static str, Value)> {
        self.value.map(|value| (self.name, value))
    }
}

#[inline]
pub(crate) fn convert<T: FromRubyArg>(ruby: &Ruby, name: &str, value: Value) -> Result<T, Error> {
    T::from_ruby_arg(ruby, value).map_err(|err| {
        if T::PRESERVE_RUBY_EXCEPTIONS && matches!(err.error_type(), ErrorType::Exception(_)) {
            err
        } else {
            arg_value_error(name, err)
        }
    })
}

/// Return `ArgumentError` listing each unknown option in first-seen order.
fn check_unknown_options(ruby: &Ruby, unknown: &IndexSet<Cow<'_, str>>) -> Result<(), Error> {
    if unknown.is_empty() {
        return Ok(());
    }

    let label = if unknown.len() == 1 {
        "unknown option:"
    } else {
        "unknown options:"
    };
    let mut message = String::from(label);
    for (index, name) in unknown.iter().enumerate() {
        if index > 0 {
            message.push(',');
        }
        message.push_str(" :");
        message.push_str(name);
    }
    Err(argument_error(ruby, message))
}
