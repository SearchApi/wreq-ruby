# frozen_string_literal: true

require "test_helper"
require "socket"
require "stringio"
require "zlib"

class ResponseBodyLocalTest < Minitest::Test
  def test_empty_204_response_body_and_json_error
    raw = "HTTP/1.1 204 No Content\r\nX-Test: empty\r\nConnection: close\r\n\r\n"

    with_http_server(raw) do |url|
      response = Wreq.get(url)
      assert_equal 204, response.code
      assert_equal "empty", response.headers["x-test"]
      assert_equal "", response.bytes
      assert_equal "", response.text
      buffered_chunks = []
      assert_nil response.chunks { |chunk| buffered_chunks << chunk }
      assert_empty buffered_chunks
      assert_raises(Wreq::DecodingError) { response.json }
      assert_equal 204, response.code
      assert_equal url, response.url
    end

    with_http_server(raw) do |url|
      chunks = []
      status = Wreq.get(url) do |response|
        response.chunks { |chunk| chunks << chunk }
        response.code
      end
      assert_empty chunks
      assert_equal 204, status
    end
  end

  def test_reusable_buffered_body_preserves_metadata_and_yields_to_chunks
    body = '{"id":42,"name":"ok"}'
    raw = [
      "HTTP/1.1 200 OK",
      "Content-Type: application/json",
      "Content-Length: #{body.bytesize}",
      "X-Trace: abc",
      "Connection: close",
      "",
      body
    ].join("\r\n")

    with_http_server(raw) do |url|
      response = Wreq.get(url)
      assert_raises(LocalJumpError) { response.chunks }

      # Non-block requests eagerly buffer the body before returning. Calling
      # chunks on a buffered response yields the buffered bytes once (binary)
      # without discarding them, matching Net::HTTP#read_body.
      first_chunks = []
      assert_nil response.chunks { |chunk| first_chunks << chunk }
      assert_equal [body.b], first_chunks
      assert_equal Encoding::ASCII_8BIT, first_chunks.first.encoding

      assert_equal body.bytesize, response.content_length
      assert_equal body.b, response.bytes
      assert_equal Encoding::ASCII_8BIT, response.bytes.encoding
      assert_equal body, response.text
      assert_equal Encoding::UTF_8, response.text.encoding
      assert_equal({"id" => 42, "name" => "ok"}, response.json)

      second_chunks = []
      assert_nil response.chunks { |chunk| second_chunks << chunk }
      assert_equal [body.b], second_chunks
      assert_equal body.b, response.bytes
      assert_equal body.bytesize, response.content_length
      assert_equal 200, response.code
      assert_equal url, response.url
      assert_equal "abc", response.headers["x-trace"]
      refute_nil response.local_addr
      refute_nil response.remote_addr
    end
  end

  def test_chunks_streaming_metadata_break_and_nested_request
    server_chunks = ["first-", "second-", "third"]
    nested_raw = "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nnested"

    with_chunked_server(server_chunks) do |url|
      with_http_server(nested_raw) do |nested_url|
        client = Wreq::Client.new
        collected = []
        nested_body = nil
        escaped = nil

        result = client.get(url) do |response|
          escaped = response
          response.chunks do |chunk|
            assert_equal 200, response.code
            assert_equal url, response.url
            collected << chunk
            if collected.size == 1
              nested_body = client.get(nested_url).text
              break
            end
          end
          :streamed
        end

        assert_equal :streamed, result
        assert_equal ["first-"], collected
        assert_equal "nested", nested_body
        assert_equal 200, escaped.code
        assert_raises(Wreq::MemoryError) { escaped.bytes }
        assert_raises(Wreq::MemoryError) { escaped.chunks { |_c| } }
      end
    end
  end

  def test_default_buffered_request_raises_on_truncated_body
    raw = [
      "HTTP/1.1 200 OK",
      "Content-Type: text/plain",
      "Transfer-Encoding: chunked",
      "Connection: close",
      "",
      "5",
      "hello",
      "A",
      "short"
    ].join("\r\n")

    with_http_server(raw) do |url|
      assert_raises(Wreq::BodyError, Wreq::ConnectionResetError, Wreq::DecodingError) do
        Wreq.get(url)
      end
    end
  end

  def test_block_auto_closes_unconsumed_stream_and_preserves_metadata
    raw = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-Keep: yes\r\nConnection: close\r\n\r\nhello"

    with_http_server(raw) do |url|
      escaped = nil
      result = Wreq.get(url) do |response|
        escaped = response
        GC.start(full_mark: true, immediate_sweep: true)
        [response.code, response.headers["x-keep"]]
      end

      assert_equal [200, "yes"], result
      assert_equal 200, escaped.code
      assert_equal 5, escaped.content_length
      assert_equal "yes", escaped.headers["x-keep"]
      assert_raises(Wreq::MemoryError) { escaped.bytes }
      assert_raises(Wreq::MemoryError) { escaped.text }
      assert_raises(Wreq::MemoryError) { escaped.chunks { |_c| } }
    end
  end

  def test_block_auto_closes_unconsumed_stream_on_break_return_and_raise
    raw = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"

    with_http_server(raw) do |url|
      escaped = nil
      result = Wreq.get(url) do |response|
        escaped = response
        break :early
      end

      assert_equal :early, result
      assert_equal 200, escaped.code
      assert_equal 5, escaped.content_length
      assert_raises(Wreq::MemoryError) { escaped.bytes }
    end

    with_http_server(raw) do |url|
      escaped = nil
      returned = lambda do
        Wreq.get(url) do |response|
          escaped = response
          return :returned
        end
      end.call

      assert_equal :returned, returned
      assert_equal 200, escaped.code
      assert_raises(Wreq::MemoryError) { escaped.bytes }
    end

    with_http_server(raw) do |url|
      escaped = nil
      error = assert_raises(RuntimeError) do
        Wreq.get(url) do |response|
          escaped = response
          raise "block boom"
        end
      end

      assert_equal "block boom", error.message
      assert_equal 200, escaped.code
      assert_raises(Wreq::MemoryError) { escaped.bytes }
    end

    with_http_server(raw) do |url|
      escaped = nil
      error = assert_raises(Interrupt) do
        Wreq.get(url) do |response|
          escaped = response
          raise Interrupt, "block interrupt"
        end
      end

      assert_equal "block interrupt", error.message
      assert_equal 200, escaped.code
      assert_raises(Wreq::MemoryError) { escaped.bytes }
    end
  end

  def test_block_buffered_body_remains_readable_and_request_methods_yield
    raw = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"

    with_http_server(raw) do |url|
      response = Wreq.request(Wreq::Method::GET, url) do |resp|
        assert_equal "hello", resp.text
        resp
      end

      assert_equal "hello", response.text
      assert_equal "hello".b, response.bytes
      assert_equal 5, response.content_length
    end

    with_http_server(raw) do |url|
      client = Wreq::Client.new
      streamed = "".b
      code = client.request(Wreq::Method::GET, url) do |resp|
        resp.chunks { |chunk| streamed << chunk }
        resp.code
      end

      assert_equal 200, code
      assert_equal "hello".b, streamed
    end
  end

  def test_close_drops_buffered_and_streaming_bodies_while_preserving_metadata
    raw = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-Keep: yes\r\nConnection: close\r\n\r\nhello"

    with_http_server(raw) do |url|
      response = Wreq.get(url)
      response.close
      response.close

      assert_equal 200, response.code
      assert_equal 5, response.content_length
      assert_equal "yes", response.headers["x-keep"]
      assert_raises(Wreq::MemoryError) { response.bytes }
      assert_raises(Wreq::MemoryError) { response.text }
      assert_raises(Wreq::MemoryError) { response.chunks { |_c| } }
    end

    with_http_server(raw) do |url|
      Wreq.get(url) do |response|
        response.close
        response.close

        assert_equal 200, response.code
        assert_equal 5, response.content_length
        assert_equal "yes", response.headers["x-keep"]
        assert_raises(Wreq::MemoryError) { response.bytes }
        assert_raises(Wreq::MemoryError) { response.chunks { |_c| } }
      end
    end
  end

  def test_gzip_decoded_for_bytes_text_and_chunks
    plain = "compressed payload " * 16
    gzipped = StringIO.new
    Zlib::GzipWriter.wrap(gzipped) { |gz| gz.write(plain) }
    payload = gzipped.string

    raw = [
      "HTTP/1.1 200 OK",
      "Content-Type: text/plain; charset=utf-8",
      "Content-Encoding: gzip",
      "Content-Length: #{payload.bytesize}",
      "Connection: close",
      "",
      ""
    ].join("\r\n").b + payload.b

    with_http_server(raw) do |url|
      response = Wreq.get(url)
      assert_equal plain, response.text
      assert_equal plain.b, response.bytes
    end

    with_http_server(raw) do |url|
      streamed = "".b
      Wreq.get(url) do |response|
        response.chunks { |chunk| streamed << chunk }
      end
      assert_equal plain.b, streamed
    end
  end

  def test_text_bom_stripping_charset_header_and_fallback_encoding
    bom_body = "\xEF\xBB\xBFhello".b
    bom_raw = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: #{bom_body.bytesize}\r\nConnection: close\r\n\r\n".b + bom_body

    with_http_server(bom_raw) do |url|
      response = Wreq.get(url)
      assert_equal "hello", response.text
      assert_equal bom_body, response.bytes
      assert_raises(ArgumentError) { response.text("utf-8", "extra") }
    end

    # 0x80 is € in windows-1252.
    win1252_body = "price: \x8010".b
    with_charset_raw = "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=windows-1252\r\nContent-Length: #{win1252_body.bytesize}\r\nConnection: close\r\n\r\n".b + win1252_body
    without_charset_raw = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: #{win1252_body.bytesize}\r\nConnection: close\r\n\r\n".b + win1252_body

    with_http_server(with_charset_raw) do |url|
      assert_equal "price: \u20AC10", Wreq.get(url).text
    end

    with_http_server(without_charset_raw) do |url|
      response = Wreq.get(url)
      assert_equal "price: \u20AC10", response.text("windows-1252")
      assert_equal "price: \uFFFD10", response.text
    end
  end

  def test_options_numeric_bounds_and_rhash_headers
    client = Wreq::Client.new

    overflow_err = assert_raises(ArgumentError) { client.get("http://127.0.0.1:1/", timeout: 2**256) }
    assert_includes overflow_err.message, ":timeout"

    negative_err = assert_raises(ArgumentError) { client.get("http://127.0.0.1:1/", timeout: -1) }
    assert_includes negative_err.message, ":timeout"

    float_err = assert_raises(TypeError) { client.get("http://127.0.0.1:1/", timeout: 1.5) }
    assert_includes float_err.message, ":timeout"

    extra_arg_err = assert_raises(ArgumentError) { client.get("http://127.0.0.1:1/", {}, {}) }
    assert_kind_of ArgumentError, extra_arg_err

    headers = Wreq::Headers.new(
      "X-Single" => "one",
      :x_multi => ["a", "b"],
      "X-Empty" => []
    )
    assert_equal "one", headers["x-single"]
    assert_equal ["a", "b"], headers["x-multi"]
    refute headers.key?("x-empty")

    assert_raises(Wreq::BuilderError) { Wreq::Headers.new("X-Bad" => 123) }

    interrupt_obj = Object.new
    interrupt_obj.define_singleton_method(:to_str) { raise Interrupt, "stop" }
    err = assert_raises(Interrupt) { Wreq::Headers.new("X-Interrupt" => interrupt_obj) }
    assert_equal "stop", err.message
  end

  def test_concurrent_requests_on_shared_client
    raw = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"

    with_multi_http_server(16, raw) do |url|
      client = Wreq::Client.new
      threads = 16.times.map do |idx|
        Thread.new do
          resp = client.get(url, headers: {"X-Worker" => idx.to_s})
          [resp.code, resp.text]
        end
      end

      results = threads.map(&:value)
      assert_equal Array.new(16, [200, "ok"]), results
    end
  end

  private

  def with_http_server(raw_response)
    with_multi_http_server(1, raw_response) { |url| yield url }
  end

  def with_multi_http_server(count, raw_response)
    server = TCPServer.new("127.0.0.1", 0)
    port = server.addr[1]
    thread = Thread.new do
      count.times do
        socket = server.accept
        begin
          while (line = socket.gets)
            break if line == "\r\n"
          end
          socket.write(raw_response)
        ensure
          socket.close unless socket.closed?
        end
      end
    rescue IOError, SystemCallError
      nil
    ensure
      server.close unless server.closed?
    end
    thread.report_on_exception = false

    yield "http://127.0.0.1:#{port}/"
  ensure
    server&.close unless server&.closed?
    thread&.join(5)
  end

  def with_chunked_server(chunks)
    server = TCPServer.new("127.0.0.1", 0)
    port = server.addr[1]
    thread = Thread.new do
      socket = server.accept
      begin
        while (line = socket.gets)
          break if line == "\r\n"
        end
        socket.write("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
        chunks.each do |chunk|
          socket.write("#{chunk.bytesize.to_s(16)}\r\n#{chunk}\r\n")
          socket.flush
          sleep 0.02
        end
        socket.write("0\r\n\r\n")
      ensure
        socket.close unless socket.closed?
      end
    rescue IOError, SystemCallError
      nil
    ensure
      server.close unless server.closed?
    end
    thread.report_on_exception = false

    yield "http://127.0.0.1:#{port}/"
  ensure
    server&.close unless server&.closed?
    thread&.join(5)
  end
end
