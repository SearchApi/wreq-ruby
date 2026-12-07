use std::cell::{Ref, RefCell, RefMut};

use bytes::Bytes;
use encoding_rs::{Encoding, UTF_8};
use http::{HeaderMap, header::CONTENT_TYPE, response::Response as HttpResponse};
use http_body::Body as _;
use http_body_util::{BodyExt, Collected};
use magnus::{Error, Module, RArray, RModule, RString, Ruby, Value, scan_args::scan_args};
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
    /// `body` is [`BodyState::Stream`]). Only `None` transiently while an in-place
    /// body read is awaiting without the GVL.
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

    /// Take the live `wreq::Response` out for in-place `BodyExt::collect` without
    /// re-boxing `wreq::Body` through `HttpResponse::from`.
    fn take_live_response(&mut self) -> Option<wreq::Response> {
        if !matches!(self.body, BodyState::Stream) {
            return None;
        }
        let response = self.response.take()?;
        self.content_length = Some(response.content_length());
        self.body = BodyState::Consumed;
        Some(response)
    }

    /// Detach the live `wreq::Body` for streaming (`chunks`) or `close`, immediately
    /// restoring the bodyless metadata response so callers can keep inspecting
    /// status, headers, URL, addresses, and TLS info while streaming.
    fn detach_body(&mut self) -> Option<wreq::Body> {
        let response = self.take_live_response()?;
        let (meta, body) = split_response_body(response);
        self.response = Some(meta);
        Some(body)
    }
}

/// Split a `wreq::Response` into a bodyless metadata shell and its owned `wreq::Body`.
fn split_response_body(response: wreq::Response) -> (wreq::Response, wreq::Body) {
    let (parts, body) = HttpResponse::from(response).into_parts();
    let meta = wreq::Response::from(HttpResponse::from_parts(parts, wreq::Body::default()));
    (meta, body)
}

impl Response {
    /// Wrap a received `wreq::Response` with a live streaming body.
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

    /// Wrap a received `wreq::Response` whose body has already been collected.
    pub(crate) fn from_buffered(
        response: wreq::Response,
        content_length: Option<u64>,
        bytes: Bytes,
        runtime: RuntimeHandle,
    ) -> Self {
        Response(ProcessLocal::new(ResponseInner {
            runtime,
            state: RefCell::new(ResponseState {
                response: Some(response),
                content_length: Some(content_length),
                body: BodyState::Buffered(bytes),
            }),
        }))
    }

    /// Close any unconsumed streaming body when a request block exits.
    ///
    /// Leaves already-buffered or already-consumed responses intact, and skips
    /// `nogvl` when unwinding from a block exception, `break`, `return`, or
    /// thread termination.
    pub(crate) fn close_after_block(&self, ruby: &Ruby, allow_nogvl: bool) {
        let Ok(inner) = self.0.get(ruby) else {
            return;
        };
        let body = inner
            .state
            .try_borrow_mut()
            .ok()
            .and_then(|mut state| state.detach_body());
        if let Some(body) = body {
            if allow_nogvl {
                gvl::nogvl(move || drop(body));
            } else {
                drop(body);
            }
        }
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
    /// Drains the live `wreq::Response` directly via its `http_body::Body` impl
    /// without re-boxing through `HttpResponse::from`. Because the async future
    /// borrows `&mut response`, metadata can always be restored cleanly even if
    /// reading fails or is interrupted.
    fn collect_bytes(&self, ruby: &Ruby, inner: &ResponseInner) -> Result<Bytes, Error> {
        let mut response = {
            let mut state = Self::borrow_state_mut(ruby, inner)?;
            match &state.body {
                BodyState::Buffered(bytes) => return Ok(bytes.clone()),
                BodyState::Consumed => return Err(memory_error(ruby)),
                BodyState::Stream => state
                    .take_live_response()
                    .ok_or_else(|| memory_error(ruby))?,
            }
        };

        if response.is_end_stream() {
            let (meta, _drained_body) = split_response_body(response);
            let mut state = Self::borrow_state_mut(ruby, inner)?;
            state.response = Some(meta);
            state.body = BodyState::Buffered(Bytes::new());
            return Ok(Bytes::new());
        }

        let result = inner.runtime.block_on(ruby, async {
            BodyExt::collect(&mut response)
                .await
                .map(Collected::to_bytes)
        });

        let (meta, _drained_body) = split_response_body(response);
        match result {
            Ok(Ok(bytes)) => {
                let mut state = Self::borrow_state_mut(ruby, inner)?;
                state.response = Some(meta);
                state.body = BodyState::Buffered(bytes.clone());
                Ok(bytes)
            }
            Ok(Err(err)) => {
                Self::borrow_state_mut(ruby, inner)?.response = Some(meta);
                Err(wreq_error(ruby, err))
            }
            Err(interrupt) => {
                // Propagate interruption without re-entering `nogvl`; dropping the
                // detached body cancels any remaining stream while restoring metadata.
                Self::borrow_state_mut(ruby, inner)?.response = Some(meta);
                Err(interrupt)
            }
        }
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
            resolve_encoding(state.response(ruby)?.headers(), default_encoding.as_deref())
        };
        let bytes = rb_self.collect_bytes(ruby, inner)?;
        let (text, _, _) = encoding.decode(&bytes);
        Ok(ruby.str_new(text.as_ref()))
    }

    /// Parse the response body as JSON while preserving arbitrary integer precision.
    ///
    /// # Errors
    ///
    /// Returns `Wreq::DecodingError` for malformed JSON, or `Wreq::ForkError`,
    /// `Wreq::MemoryError`, `Wreq::InterruptError`, and transport errors.
    pub fn json(ruby: &Ruby, rb_self: &Self) -> Result<Value, Error> {
        let inner = rb_self.0.get(ruby)?;
        let bytes = rb_self.collect_bytes(ruby, inner)?;
        let json: Json = serde_json::from_slice(&bytes).map_err(|err| decoding_error(ruby, err))?;
        serde_magnus::serialize(ruby, &json)
    }

    /// Yield response body chunks to the given Ruby block.
    ///
    /// On a streaming response (inside a request block), consumes the live body
    /// stream frame-by-frame without buffering. On a buffered response, yields
    /// the buffered bytes once if non-empty without discarding them.
    ///
    /// # Errors
    ///
    /// Returns `LocalJumpError` when called without a block, `Wreq::ForkError`,
    /// `Wreq::MemoryError` if the body was already streamed or closed,
    /// `Wreq::InterruptError`, or the mapped `wreq` body error.
    pub fn chunks(ruby: &Ruby, rb_self: &Self) -> Result<(), Error> {
        enum Source {
            Buffered(Bytes),
            Stream(wreq::Body),
        }

        if !ruby.block_given() {
            return Err(no_block_given_error(ruby));
        }

        let inner = rb_self.0.get(ruby)?;
        let source = {
            let mut state = Self::borrow_state_mut(ruby, inner)?;
            match &state.body {
                BodyState::Buffered(bytes) => Source::Buffered(bytes.clone()),
                BodyState::Stream => {
                    Source::Stream(state.detach_body().ok_or_else(|| memory_error(ruby))?)
                }
                BodyState::Consumed => return Err(memory_error(ruby)),
            }
        };

        match source {
            Source::Buffered(bytes) => {
                if !bytes.is_empty() {
                    let _: Value = ruby.yield_value(bytes)?;
                }
            }
            Source::Stream(mut body) => {
                while !body.is_end_stream() {
                    let Some(chunk) = inner
                        .runtime
                        .block_on(ruby, next_data_chunk(&mut body))?
                        .transpose()
                        .map_err(|err| wreq_error(ruby, err))?
                    else {
                        break;
                    };
                    // Propagate block exceptions or `break` jumps directly without re-entering
                    // `nogvl`; dropping `body` on unwind releases the stream safely.
                    let _: Value = ruby.yield_value(chunk)?;
                }
            }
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

/// Collect a `wreq::Response` body in place and drop its drained body wrapper
/// (releasing timeout timers and decoder buffers) while preserving metadata.
pub(crate) async fn collect_response(
    mut response: wreq::Response,
) -> wreq::Result<(wreq::Response, Option<u64>, Bytes)> {
    let content_length = response.content_length();
    let bytes = if response.is_end_stream() {
        Bytes::new()
    } else {
        BodyExt::collect(&mut response).await?.to_bytes()
    };
    let (meta, drained_body) = split_response_body(response);
    drop(drained_body);
    Ok((meta, content_length, bytes))
}

/// Resolve response text encoding matching `wreq::Response::text_with_charset`.
fn resolve_encoding(headers: &HeaderMap, default_encoding: Option<&str>) -> &'static Encoding {
    let header_charset = headers
        .get(CONTENT_TYPE)
        .filter(|value| value.as_bytes().contains(&b';'))
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Mime>().ok());

    let encoding_name = header_charset
        .as_ref()
        .and_then(|mime| mime.get_param("charset").map(|charset| charset.as_str()))
        .or(default_encoding);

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
