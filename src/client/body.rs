pub mod form;
pub mod json;
pub mod stream;

use crate::error::type_error;
use bytes::Bytes;
use futures_util::StreamExt;
use magnus::{
    Error, Module, Object, RModule, RString, Ruby, TryConvert, Value, function, method,
    typed_data::Obj, value::ReprValue,
};

use crate::RModuleExt;

/// Represents the body of an HTTP request.
/// Accepts string-like values as bytes and a body sender as a stream.
pub enum Body {
    /// Static bytes body
    Bytes(Bytes),
    /// Streaming body
    Stream(stream::ReceiverStream<Bytes>),
}

impl TryConvert for Body {
    /// Convert a request body, giving a string-like sender's bytes precedence over its stream.
    ///
    /// # Errors
    ///
    /// Propagates exceptions from Ruby's `to_str` unchanged. Invalid body types
    /// and unavailable stream receivers return binding errors.
    fn try_convert(value: Value) -> Result<Self, Error> {
        if let Some(s) = RString::from_value(value) {
            return Ok(Body::Bytes(s.to_bytes()));
        }
        let converted: Option<Value> = value.check_funcall("to_str", ()).transpose()?;
        if let Some(string) = converted.and_then(RString::from_value) {
            return Ok(Body::Bytes(string.to_bytes()));
        }

        let ruby = Ruby::get_with(value);
        if let Ok(sender) = Obj::<stream::BodySender>::try_convert(value) {
            return sender.take_receiver(&ruby).map(Body::Stream);
        }

        let reason = if converted.is_some() {
            "to_str must return a String"
        } else {
            "expected a String or Wreq::BodySender"
        };
        Err(type_error(&ruby, reason))
    }
}

impl From<Body> for wreq::Body {
    fn from(body: Body) -> Self {
        match body {
            Body::Bytes(b) => wreq::Body::from(b),
            Body::Stream(stream) => {
                let try_stream = stream.map(Ok::<Bytes, std::io::Error>);
                wreq::Body::wrap_stream(try_stream)
            }
        }
    }
}

pub fn include(gem_module: &RModule) -> Result<(), Error> {
    let sender_class = gem_module.define_wrapped_class::<stream::BodySender>("BodySender")?;
    sender_class.define_singleton_method("new", function!(stream::BodySender::new, -1))?;
    sender_class.define_method("push", method!(stream::BodySender::push, 1))?;
    sender_class.define_method("close", magnus::method!(stream::BodySender::close, 0))?;
    sender_class.define_method("closed?", magnus::method!(stream::BodySender::is_closed, 0))?;
    Ok(())
}
