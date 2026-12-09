#![deny(unsafe_code)]
#![allow(clippy::wrong_self_convention)]

#[macro_use]
mod macros;
mod arch;
mod args;
mod client;
mod cookie;
mod emulate;
mod error;
mod gvl;
mod header;
mod http;
mod rt;
mod tls;

use magnus::{Error, Module, Ruby, Value};

use crate::{
    client::{req::Request, resp::Response},
    http::Method,
};

const RUBY_MODULE_NAME: &str = "Wreq";
const VERSION: &str = include_str!("../VERSION");

/// Send a HTTP request.
#[inline]
pub fn request(ruby: &Ruby, args: &[Value]) -> Result<Response, magnus::Error> {
    Request::from_method_args(args)?.send(ruby, None)
}

/// Send a GET request.
#[inline]
pub fn get(ruby: &Ruby, args: &[Value]) -> Result<Response, magnus::Error> {
    Request::from_url_args(Method::GET, args)?.send(ruby, None)
}

/// Send a POST request.
#[inline]
pub fn post(ruby: &Ruby, args: &[Value]) -> Result<Response, magnus::Error> {
    Request::from_url_args(Method::POST, args)?.send(ruby, None)
}

/// Send a PUT request.
#[inline]
pub fn put(ruby: &Ruby, args: &[Value]) -> Result<Response, magnus::Error> {
    Request::from_url_args(Method::PUT, args)?.send(ruby, None)
}

/// Send a DELETE request.
#[inline]
pub fn delete(ruby: &Ruby, args: &[Value]) -> Result<Response, magnus::Error> {
    Request::from_url_args(Method::DELETE, args)?.send(ruby, None)
}

/// Send a HEAD request.
#[inline]
pub fn head(ruby: &Ruby, args: &[Value]) -> Result<Response, magnus::Error> {
    Request::from_url_args(Method::HEAD, args)?.send(ruby, None)
}

/// Send an OPTIONS request.
#[inline]
pub fn options(ruby: &Ruby, args: &[Value]) -> Result<Response, magnus::Error> {
    Request::from_url_args(Method::OPTIONS, args)?.send(ruby, None)
}

/// Send a TRACE request.
#[inline]
pub fn trace(ruby: &Ruby, args: &[Value]) -> Result<Response, magnus::Error> {
    Request::from_url_args(Method::TRACE, args)?.send(ruby, None)
}

/// Send a PATCH request.
#[inline]
pub fn patch(ruby: &Ruby, args: &[Value]) -> Result<Response, magnus::Error> {
    Request::from_url_args(Method::PATCH, args)?.send(ruby, None)
}

/// wreq ruby binding
#[magnus::init]
fn init(ruby: &Ruby) -> Result<(), Error> {
    let gem_module = ruby.define_module(RUBY_MODULE_NAME)?;
    gem_module.const_set("VERSION", VERSION.trim_end())?;
    error::include(ruby, &gem_module)?;
    gem_module.define_module_function("request", magnus::function!(request, -1))?;
    gem_module.define_module_function("get", magnus::function!(get, -1))?;
    gem_module.define_module_function("post", magnus::function!(post, -1))?;
    gem_module.define_module_function("put", magnus::function!(put, -1))?;
    gem_module.define_module_function("delete", magnus::function!(delete, -1))?;
    gem_module.define_module_function("head", magnus::function!(head, -1))?;
    gem_module.define_module_function("options", magnus::function!(options, -1))?;
    gem_module.define_module_function("trace", magnus::function!(trace, -1))?;
    gem_module.define_module_function("patch", magnus::function!(patch, -1))?;
    http::include(ruby, &gem_module)?;
    header::include(ruby, &gem_module)?;
    cookie::include(ruby, &gem_module)?;
    tls::include(ruby, &gem_module)?;
    client::include(ruby, &gem_module)?;
    emulate::include(ruby, &gem_module)?;
    Ok(())
}
