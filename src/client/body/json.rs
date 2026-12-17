//! JSON conversion at the Ruby request and response boundary.
//!
//! Request conversion builds an owned [`Json`] tree from Ruby values before
//! network I/O. For responses, `Response#json` buffers the body and parses its
//! bytes with `serde_json::from_slice` without the GVL. With the GVL reacquired,
//! it maps parser errors to `Wreq::DecodingError` or converts the parsed tree
//! to Ruby values with `serde_magnus::serialize`.
//!
//! The underlying `serde_json` configuration preserves object insertion order
//! and arbitrary-size integer tokens in both directions.

use ::serde::{Deserialize, Serialize};
use magnus::{Error, Ruby, TryConvert, Value};
use serde_magnus::deserialize_json;

use crate::error::json_serialization_error;

/// An owned JSON tree shared by request and response conversion.
///
/// This wrapper keeps the configured `serde_json::Value` representation private
/// so callers use the same precision and ordering behavior in both directions.
#[derive(Deserialize, Serialize)]
#[serde(transparent)]
pub struct Json(serde_json::Value);

/// Convert supported Ruby request values into an owned JSON tree.
///
/// Supported values are `Hash`, `Array`, `String`, `Symbol`, `Integer`, finite
/// `Float`, booleans, and `nil`. Hash keys must be strings or symbols. Arrays
/// and hashes are limited to 100 nesting levels, which also bounds cyclic input.
/// Unsupported values are reported as `Wreq::BuilderError` before network I/O.
impl TryConvert for Json {
    fn try_convert(value: Value) -> Result<Self, Error> {
        let ruby = Ruby::get_with(value);
        deserialize_json(&ruby, value)
            .map(Self)
            .map_err(|error| json_serialization_error(&ruby, error))
    }
}

#[cfg(test)]
mod tests {
    use super::Json;

    #[test]
    fn preserves_number_precision_and_object_order() {
        let source = br#"{"second":115792089237316195423570985008687907853269984665640564039457584007913129639936,"first":1}"#;
        let json: Json = serde_json::from_slice(source).unwrap();

        assert_eq!(source, serde_json::to_vec(&json).unwrap().as_slice());
    }
}
