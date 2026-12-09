use std::cell::{Ref, RefCell, RefMut};

use bytes::Bytes;
use encoding_rs::{Encoding, UTF_8};
use http::{HeaderMap, header::CONTENT_TYPE, response::Response as HttpResponse};
use http_body::Body as _;
use http_body_util::{BodyExt, Collected};
use magnus::{
    Error, Module, RArray, RModule, RString, Ruby, Value,
    rb_sys::{AsRawValue, protect},
    scan_args::scan_args,
};
use mime::Mime;

use crate::{
    arch::ProcessLocal,
    client::body::json::Json,
    cookie::Cookie,
    error::{decoding_error, memory_error, no_block_given_error, wreq_error},
    gvl,
    header::Headers,
    http::{StatusCode, Version},
    rt::RuntimeHandle,
    tls::TlsInfo,
};

/// A response from a request.
#[magnus::wrap(class = "Wreq::Response", free_immediately, size)]
pub struct Response(ProcessLocal<ResponseInner>);

/// Inner response state owned by the process that received it.
struct ResponseInner {
    runtime: RuntimeHandle,
    /// Guarded by Ruby's GVL; no borrow is held across no-GVL awaits, drops, or Ruby yields.
    state: RefCell<ResponseState>,
}

/// Response metadata and body lifecycle state.
///
/// Metadata stays inside `wreq::Response` and is queried lazily on demand rather
/// than eagerly extracted when the response is constructed.
struct ResponseState {
    /// Underlying native response retaining metadata (and the live body while
    /// `body` is [`BodyState::Stream`]). Only absent inside `detach_body`
    /// while the GVL and the mutable state borrow are held.
    response: Option<wreq::Response>,
    /// Captured before draining or detaching the live body so `content_length`
    /// stays stable after reading, streaming, or closing the body.
    content_length: Option<Option<u64>>,
    body: BodyState,
}

/// Lifecycle state of an HTTP response body.
enum BodyState {
    /// Unconsumed streaming body still owned by `ResponseState::response`.
    Stream,
    /// Fully read body bytes retained for repeated `bytes`/`text`/`json` calls.
    Buffered(Bytes),
    /// Body was detached for streaming, closed, or interrupted while reading.
    Consumed,
}

impl ResponseState {
    /// Borrow the underlying native response metadata.
    #[inline]
    fn response(&self, ruby: &Ruby) -> Result<&wreq::Response, Error> {
        self.response.as_ref().ok_or_else(|| memory_error(ruby))
    }

    /// Return the response content length, querying the live body lazily until detached.
    #[inline]
    fn content_length(&self, ruby: &Ruby) -> Result<Option<u64>, Error> {
        match self.content_length {
            Some(len) => Ok(len),
            None => Ok(self.response(ruby)?.content_length()),
        }
    }

    /// Leave metadata in place before releasing the GVL. Ruby can deliver a
    /// pending interrupt before the native wait returns to its caller.
    fn detach_body(&mut self) -> Option<wreq::Body> {
        if !matches!(self.body, BodyState::Stream) {
            return None;
        }
        let response = self.response.take()?;
        self.content_length = Some(response.content_length());
        let mut response = HttpResponse::from(response);
        let body = std::mem::take(response.body_mut());
        self.response = Some(wreq::Response::from(response));
        self.body = BodyState::Consumed;
        Some(body)
    }
}

impl Response {
    /// Wrap a received `wreq::Response` without eagerly extracting metadata fields.
    pub(crate) fn from_stream(response: wreq::Response, runtime: RuntimeHandle) -> Self {
        Response(ProcessLocal::new(ResponseInner {
            runtime,
            state: RefCell::new(ResponseState {
                response: Some(response),
                content_length: None,
                body: BodyState::Stream,
            }),
        }))
    }

    /// Borrow shared response state without panicking if re-entered.
    #[inline]
    fn borrow_state<'a>(
        ruby: &Ruby,
        inner: &'a ResponseInner,
    ) -> Result<Ref<'a, ResponseState>, Error> {
        inner.state.try_borrow().map_err(|_| memory_error(ruby))
    }

    /// Borrow mutable response state without panicking if re-entered.
    #[inline]
    fn borrow_state_mut<'a>(
        ruby: &Ruby,
        inner: &'a ResponseInner,
    ) -> Result<RefMut<'a, ResponseState>, Error> {
        inner.state.try_borrow_mut().map_err(|_| memory_error(ruby))
    }

    /// Ensure the response body is buffered and return a cheap `Bytes` handle.
    ///
    /// The future owns the detached body. Only a successful read replaces
    /// `Consumed` with cached bytes.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::MemoryError` for an unavailable body, or propagates
    /// cancellation and transport errors without discarding metadata.
    fn collect_bytes(&self, ruby: &Ruby, inner: &ResponseInner) -> Result<Bytes, Error> {
        let body = {
            let mut state = Self::borrow_state_mut(ruby, inner)?;
            if let BodyState::Buffered(bytes) = &state.body {
                return Ok(bytes.clone());
            }
            state.detach_body().ok_or_else(|| memory_error(ruby))?
        };

        let bytes = if body.is_end_stream() {
            Bytes::new()
        } else {
            inner
                .runtime
                .block_on(ruby, async move {
                    body.collect().await.map(Collected::to_bytes)
                })?
                .map_err(|err| wreq_error(ruby, err))?
        };
        Self::borrow_state_mut(ruby, inner)?.body = BodyState::Buffered(bytes.clone());
        Ok(bytes)
    }

    /// Detach the unbuffered response stream for one-shot `chunks` iteration.
    ///
    /// Leaves `Buffered` bodies intact while reporting `Wreq::MemoryError`.
    fn take_stream(&self, ruby: &Ruby, inner: &ResponseInner) -> Result<wreq::Body, Error> {
        Self::borrow_state_mut(ruby, inner)?
            .detach_body()
            .ok_or_else(|| memory_error(ruby))
    }
}

impl Response {
    /// Get the response status code as a u16.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` when the response belongs to a parent process.
    #[inline]
    pub fn code(ruby: &Ruby, rb_self: &Self) -> Result<u16, Error> {
        let inner = rb_self.0.get(ruby)?;
        Ok(Self::borrow_state(ruby, inner)?
            .response(ruby)?
            .status()
            .as_u16())
    }

    /// Get the response status code.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` when the response belongs to a parent process.
    #[inline]
    pub fn status(ruby: &Ruby, rb_self: &Self) -> Result<StatusCode, Error> {
        let inner = rb_self.0.get(ruby)?;
        Ok(StatusCode::from(
            Self::borrow_state(ruby, inner)?.response(ruby)?.status(),
        ))
    }

    /// Get the response HTTP version.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` when the response belongs to a parent process.
    #[inline]
    pub fn version(ruby: &Ruby, rb_self: &Self) -> Result<Version, Error> {
        let inner = rb_self.0.get(ruby)?;
        Ok(Version::from_ffi(
            Self::borrow_state(ruby, inner)?.response(ruby)?.version(),
        ))
    }

    /// Get the response URL.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` when the response belongs to a parent process.
    #[inline]
    pub fn url(ruby: &Ruby, rb_self: &Self) -> Result<String, Error> {
        let inner = rb_self.0.get(ruby)?;
        Ok(Self::borrow_state(ruby, inner)?
            .response(ruby)?
            .uri()
            .to_string())
    }

    /// Get the content length of the response, if known.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` when the response belongs to a parent process.
    #[inline]
    pub fn content_length(ruby: &Ruby, rb_self: &Self) -> Result<Option<u64>, Error> {
        let inner = rb_self.0.get(ruby)?;
        Self::borrow_state(ruby, inner)?.content_length(ruby)
    }

    /// Get the response cookies.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` when the response belongs to a parent process.
    pub fn cookies(ruby: &Ruby, rb_self: &Self) -> Result<RArray, Error> {
        let inner = rb_self.0.get(ruby)?;
        let cookies = {
            let state = Self::borrow_state(ruby, inner)?;
            Cookie::extract_headers_cookies(state.response(ruby)?.headers())
        };
        let ary = ruby.ary_new_capa(cookies.len());
        for cookie in cookies {
            ary.push(cookie)?;
        }
        Ok(ary)
    }

    /// Get the response headers.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` when the response belongs to a parent process.
    #[inline]
    pub fn headers(ruby: &Ruby, rb_self: &Self) -> Result<Headers, Error> {
        let inner = rb_self.0.get(ruby)?;
        Ok(Headers::from(
            Self::borrow_state(ruby, inner)?
                .response(ruby)?
                .headers()
                .clone(),
        ))
    }

    /// Get the local socket address, if available.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` when the response belongs to a parent process.
    #[inline]
    pub fn local_addr(ruby: &Ruby, rb_self: &Self) -> Result<Option<String>, Error> {
        let inner = rb_self.0.get(ruby)?;
        Ok(Self::borrow_state(ruby, inner)?
            .response(ruby)?
            .local_addr()
            .map(|addr| addr.to_string()))
    }

    /// Get the remote socket address, if available.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` when the response belongs to a parent process.
    #[inline]
    pub fn remote_addr(ruby: &Ruby, rb_self: &Self) -> Result<Option<String>, Error> {
        let inner = rb_self.0.get(ruby)?;
        Ok(Self::borrow_state(ruby, inner)?
            .response(ruby)?
            .remote_addr()
            .map(|addr| addr.to_string()))
    }

    /// Return peer certificate data retained for this response.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` when the response belongs to a parent process.
    fn tls_info(ruby: &Ruby, rb_self: &Self) -> Result<Option<TlsInfo>, Error> {
        let inner = rb_self.0.get(ruby)?;
        Ok(Self::borrow_state(ruby, inner)?
            .response(ruby)?
            .extensions()
            .get::<wreq::tls::TlsInfo>()
            .cloned()
            .map(TlsInfo))
    }

    /// Get the response body as raw bytes.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError`, `Wreq::MemoryError`, `Wreq::InterruptError`,
    /// or the mapped `wreq` body error.
    pub fn bytes(ruby: &Ruby, rb_self: &Self) -> Result<Bytes, Error> {
        let inner = rb_self.0.get(ruby)?;
        rb_self.collect_bytes(ruby, inner)
    }

    /// Get the full response text, honoring `Content-Type` charset or an optional fallback.
    /// Decode the buffered bytes without the GVL, then create the Ruby string with it held.
    ///
    /// # Errors
    ///
    /// Returns `ArgumentError`/`TypeError` for invalid arguments, `Wreq::ForkError`,
    /// `Wreq::MemoryError`, `Wreq::InterruptError`, or the mapped `wreq` body error.
    pub fn text(ruby: &Ruby, rb_self: &Self, args: &[Value]) -> Result<RString, Error> {
        let default_encoding = if args.is_empty() {
            None
        } else {
            scan_args::<(), (Option<String>,), (), (), (), ()>(args)?
                .optional
                .0
        };
        let inner = rb_self.0.get(ruby)?;
        let encoding = {
            let state = Self::borrow_state(ruby, inner)?;
            resolve_encoding(state.response(ruby)?.headers(), default_encoding)
        };
        let bytes = rb_self.collect_bytes(ruby, inner)?;
        let (text, _, _) = decode_without_gvl(ruby, || encoding.decode(&bytes))?;
        Ok(ruby.str_new(text.as_ref()))
    }

    /// Parse the response body as JSON while preserving arbitrary integer precision.
    /// Only the native parser runs without the GVL. Error mapping and Ruby conversion require it.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::DecodingError` for malformed JSON, or `Wreq::ForkError`,
    /// `Wreq::MemoryError`, `Wreq::InterruptError`, and transport errors.
    pub fn json(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        let inner = rb_self.0.get(ruby)?;
        let bytes = rb_self.collect_bytes(ruby, inner)?;
        match decode_without_gvl(ruby, || serde_json::from_slice::<Json>(&bytes))? {
            Ok(json) => serde_magnus::serialize(ruby, &json),
            Err(err) => {
                let uri = Self::url(ruby, rb_self)?;
                Err(decoding_error(ruby, &uri, err))
            }
        }
    }

    /// Yield response body chunks to the given Ruby block.
    ///
    /// # Errors
    ///
    /// Returns `LocalJumpError` when called without a block, `Wreq::ForkError`,
    /// `Wreq::MemoryError` if the body was already consumed or buffered,
    /// `Wreq::InterruptError`, or the mapped `wreq` body error.
    pub fn chunks(ruby: &Ruby, rb_self: &Self) -> Result<(), Error> {
        if !ruby.block_given() {
            return Err(no_block_given_error(ruby));
        }

        let inner = rb_self.0.get(ruby)?;
        // The Ruby block can fork. Keep the detached body process-local even
        // when a block exception or a non-local return ends iteration.
        let mut stream = ProcessLocal::new(rb_self.take_stream(ruby, inner)?);

        loop {
            let body = stream.get_mut(ruby)?;
            if body.is_end_stream() {
                break;
            }
            let Some(chunk) = inner
                .runtime
                .block_on(ruby, next_data_chunk(body))?
                .transpose()
                .map_err(|err| wreq_error(ruby, err))?
            else {
                break;
            };
            let _: Value = ruby.yield_value(chunk)?;
        }

        Ok(())
    }

    /// Close the response body, dropping any unconsumed stream outside the GVL.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::ForkError` before touching a response inherited from the
    /// parent process.
    pub fn close(ruby: &Ruby, rb_self: &Self) -> Result<(), Error> {
        let inner = rb_self.0.get(ruby)?;
        let body = {
            let mut state = Self::borrow_state_mut(ruby, inner)?;
            match state.body {
                BodyState::Stream => state.detach_body(),
                BodyState::Buffered(_) => {
                    state.body = BodyState::Consumed;
                    None
                }
                BodyState::Consumed => None,
            }
        };
        if let Some(body) = body {
            gvl::nogvl(move || drop(body));
        }
        Ok(())
    }
}

/// Run a native decoder without the GVL while retaining ownership across MRI's interrupt checks.
///
/// # Errors
///
/// Returns the Ruby exception or jump from entering or leaving the no-GVL call.
fn decode_without_gvl<T>(ruby: &Ruby, mut decode: impl FnMut() -> T) -> Result<T, Error> {
    // MRI can jump before invoking the callback or after it has stored its output.
    // Both the decoder and its output live outside protect so Rust drops them in either case.
    let mut output = None;
    protect(|| {
        gvl::nogvl(|| output = Some(decode()));
        ruby.qnil().as_raw()
    })?;
    output.ok_or_else(|| Error::new(ruby.exception_runtime_error(), "no-GVL decoder did not run"))
}

/// Resolve response text encoding matching `wreq::Response::text_with_charset`.
fn resolve_encoding(headers: &HeaderMap, default_encoding: Option<String>) -> &'static Encoding {
    let header_charset = headers
        .get(CONTENT_TYPE)
        .filter(|value| value.as_bytes().contains(&b';'))
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Mime>().ok());

    let encoding_name = header_charset
        .as_ref()
        .and_then(|mime| mime.get_param("charset").map(|charset| charset.as_str()))
        .or(default_encoding.as_deref());

    match encoding_name {
        Some(name) => Encoding::for_label(name.as_bytes()).unwrap_or(UTF_8),
        None => UTF_8,
    }
}

/// Read the next data frame from a streaming `wreq::Body`, skipping trailer frames.
async fn next_data_chunk(body: &mut wreq::Body) -> Option<wreq::Result<Bytes>> {
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => {
                if let Ok(data) = frame.into_data() {
                    return Some(Ok(data));
                }
            }
            Err(err) => return Some(Err(err)),
        }
    }
    None
}

pub fn include(ruby: &Ruby, gem_module: &RModule) -> Result<(), Error> {
    let response = gem_module.define_class("Response", ruby.class_object())?;
    response.define_method("code", magnus::method!(Response::code, 0))?;
    response.define_method("status", magnus::method!(Response::status, 0))?;
    response.define_method("version", magnus::method!(Response::version, 0))?;
    response.define_method("url", magnus::method!(Response::url, 0))?;
    response.define_method(
        "content_length",
        magnus::method!(Response::content_length, 0),
    )?;
    response.define_method("cookies", magnus::method!(Response::cookies, 0))?;
    response.define_method("headers", magnus::method!(Response::headers, 0))?;
    response.define_method("local_addr", magnus::method!(Response::local_addr, 0))?;
    response.define_method("remote_addr", magnus::method!(Response::remote_addr, 0))?;
    response.define_method("bytes", magnus::method!(Response::bytes, 0))?;
    response.define_method("text", magnus::method!(Response::text, -1))?;
    response.define_method("json", magnus::method!(Response::json, 0))?;
    response.define_method("chunks", magnus::method!(Response::chunks, 0))?;
    response.define_method("close", magnus::method!(Response::close, 0))?;
    response.define_method("tls_info", magnus::method!(Response::tls_info, 0))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, mpsc},
        time::Duration,
    };

    use magnus::{Ruby, Value, prelude::*};

    use super::decode_without_gvl;
    use crate::gvl;

    #[test]
    fn interrupted_decode_drops_its_capture_and_completed_output() {
        const TIMEOUT: Duration = Duration::from_secs(10);
        Ruby::init(|ruby| {
            let (started, wait_for_start) = mpsc::channel();
            let (queued, wait_for_interrupt) = mpsc::channel();
            let interrupter = ruby.thread_create_from_fn(move |ruby| {
                gvl::nogvl(|| wait_for_start.recv_timeout(TIMEOUT)).expect("decoder started");
                let raised = ruby
                    .thread_main()
                    .funcall::<_, _, Value>("raise", ("stop decoding",));
                let _ = queued.send(());
                raised
            });

            let owner = Arc::new(());
            let captured = owner.clone();
            let result = decode_without_gvl(ruby, move || {
                let _ = started.send(());
                let _ = wait_for_interrupt.recv_timeout(TIMEOUT);
                captured.clone()
            });
            let _: Value = interrupter.funcall("value", ())?;
            assert_eq!(result.unwrap_err().to_string(), "stop decoding");
            assert_eq!(Arc::strong_count(&owner), 1);
            Ok(())
        })
        .unwrap();
    }
}
