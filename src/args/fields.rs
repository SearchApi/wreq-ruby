//! Support for generated argument parsers. Keep the original values until
//! every key has been checked, including nil supplied under both spellings.

use magnus::{Error, RHash, Ruby, Value, r_hash::ForEach, value::Qtrue};
pub(crate) use serde_magnus::options::deserialize_option;

use super::{FromRubyArg, value};
use crate::error::{arg_value_error, argument_error};

pub(crate) trait Fields {
    fn slot(&mut self, name: &str) -> Option<&mut Option<Value>>;

    #[inline]
    fn scan(&mut self, ruby: &Ruby, hash: RHash) -> Result<(), Error> {
        let mut unknown = UnknownKeys::default();
        hash.foreach(|key: Value, value: Value| {
            let name = value::text(ruby, key, "option keys must be Symbols or Strings")?;
            if let Some(slot) = self.slot(&name) {
                if slot.replace(value).is_some() {
                    return Err(argument_error(ruby, format!("duplicate option: :{name}")));
                }
            } else {
                unknown.push_unique(&name);
            }
            Ok(ForEach::Continue)
        })?;
        unknown.finish(ruby)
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
    T::from_ruby_arg(ruby, value).map_err(|err| arg_value_error(name, err))
}

/// Collect unknown option names in insertion order without allocating on valid hashes.
#[derive(Default)]
struct UnknownKeys(Vec<String>);

impl UnknownKeys {
    /// Record an unknown key name if it has not been recorded yet.
    fn push_unique(&mut self, name: &str) {
        if !self.0.iter().any(|existing| existing == name) {
            self.0.push(name.to_owned());
        }
    }

    /// Return `ArgumentError` listing every unknown option name if any were seen.
    ///
    /// # Errors
    ///
    /// Returns `ArgumentError` when at least one unknown key was collected.
    fn finish(self, ruby: &Ruby) -> Result<(), Error> {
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
