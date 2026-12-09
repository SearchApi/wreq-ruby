# frozen_string_literal: true

require "test_helper"
require "socket"
require "stringio"
require "timeout"
require "zlib"

class ResponseBodyLocalTest < Minitest::Test
  def test_metadata_remains_available_during_body_read
    with_pending_body_read do |response, reader, url, body|
      assert_equal 200, response.code
      assert_equal url, response.url
      assert_equal "pending", response.headers["x-test"]
      assert_equal 2, response.content_length
      assert_raises(Wreq::MemoryError) { response.bytes }

      body << "ok"
      assert_equal "ok", reader.value
      assert_equal "ok", response.bytes
    end
  end

  def test_metadata_survives_thread_raise_during_body_read
    with_pending_body_read do |response, reader, url|
      interrupt = Interrupt.new("stop reading")
      reader.raise(interrupt)
      assert reader.join(5)
      assert_same interrupt, reader.value
      assert_equal 200, response.code
      assert_equal url, response.url
      assert_raises(Wreq::MemoryError) { response.bytes }
    end
  end

  def test_metadata_survives_thread_kill_during_body_read
    with_pending_body_read do |response, reader, url|
      reader.kill
      assert reader.join(5)
      assert_nil reader.value
      assert_equal 200, response.code
      assert_equal url, response.url
      assert_raises(Wreq::MemoryError) { response.bytes }
    end
  end

  def test_empty_204_response_body_and_json_error
    raw = "HTTP/1.1 204 No Content\r\nX-Test: empty\r\nConnection: close\r\n\r\n"

    with_http_server(raw) do |url|
      response = Wreq.get(url)
      assert_equal 204, response.code
      assert_equal "empty", response.headers["x-test"]
      assert_equal "", response.bytes
      assert_equal "", response.text
      assert_raises(Wreq::DecodingError) { response.json }
      assert_equal 204, response.code
      assert_equal url, response.url
    end

    with_http_server(raw) do |url|
      response = Wreq.get(url)
      chunks = []
      response.chunks { |chunk| chunks << chunk }
      assert_empty chunks
      assert_equal 204, response.code
    end
  end

  def test_reusable_body_preserves_metadata_and_survives_chunks_error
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
      assert_equal body.bytesize, response.content_length
      assert_equal body.b, response.bytes
      assert_equal Encoding::ASCII_8BIT, response.bytes.encoding
      assert_equal body, response.text
      assert_equal Encoding::UTF_8, response.text.encoding
      assert_equal({"id" => 42, "name" => "ok"}, response.json)

      # Attempting to stream an already buffered response raises MemoryError
      # without discarding the cached bytes.
      assert_raises(Wreq::MemoryError) { response.chunks { |_chunk| } }
      assert_equal body.b, response.bytes
      assert_equal body.bytesize, response.content_length
      assert_equal 200, response.code
      assert_equal url, response.url
      assert_equal "abc", response.headers["x-trace"]
      refute_nil response.local_addr
      refute_nil response.remote_addr
    end
  end

  def test_json_error_includes_final_url_and_parser_message
    invalid = "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\n?"
    with_http_server(invalid) do |url|
      final_url = "#{url}invalid.json"
      redirect = "HTTP/1.1 302 Found\r\nLocation: #{final_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
      with_http_server(redirect) do |start_url|
        response = Wreq.get(start_url, allow_redirects: true)
        error = assert_raises(Wreq::DecodingError) { response.json }

        assert_equal "error decoding response body for uri (#{final_url}): expected value at line 1 column 1", error.message
      end
    end
  end

  def test_large_bytes_are_mutable_and_independent_of_other_body_reads
    text = "a" * (64 * 1024)
    body = %("#{text}")
    raw = ["HTTP/1.1 200 OK", "Content-Length: #{body.bytesize}", "X-Test: first",
      "X-Test: second", "Connection: close", "", body].join("\r\n")

    saved_reads = with_multi_http_server(2, raw) do |url|
      [:bytes, :json].map do |first_read|
        response = Wreq.get(url)
        assert_equal text, response.json if first_read == :json
        # Promote the response before it acquires its reference to a young string.
        3.times { GC.start }
        response.bytes.clear
        shared = response.bytes
        assert_equal body.b, shared
        assert_equal Encoding::BINARY, shared.encoding
        refute_predicate shared, :frozen?
        shared.force_encoding(Encoding::UTF_8)
        shared.setbyte(0, 0)
        3.times { GC.start(full_mark: false) }
        GC.compact

        next_read = response.bytes
        assert_equal body.b, next_read
        assert_equal Encoding::BINARY, next_read.encoding
        assert_equal ["first", "second"], response.headers.get_all("x-test")
        assert_equal body.bytesize, response.content_length
        assert_equal body, response.text
        assert_equal text, response.json
        assert_raises(Wreq::MemoryError) { response.chunks { |_| } }

        response.close
        assert_raises(Wreq::MemoryError) { response.bytes }
        assert_raises(Wreq::MemoryError) { response.text }
        assert_raises(Wreq::MemoryError) { response.json }
        next_read
      end
    end

    GC.compact
    saved_reads.each do |read|
      assert_equal body.b, read
      read.clear
    end
  end

  def test_chunks_streaming_metadata_break_and_nested_request
    server_chunks = ["first-", "second-", "third"]
    nested_raw = "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nnested"

    with_chunked_server(server_chunks) do |url|
      with_http_server(nested_raw) do |nested_url|
        client = Wreq::Client.new
        response = client.get(url)
        collected = []
        nested_body = nil

        response.chunks do |chunk|
          assert_equal 200, response.code
          assert_equal url, response.url
          collected << chunk
          if collected.size == 1
            nested_body = client.get(nested_url).text
            break
          end
        end

        assert_equal ["first-"], collected
        assert_equal "nested", nested_body
        assert_equal 200, response.code
        assert_raises(Wreq::MemoryError) { response.bytes }
        assert_raises(Wreq::MemoryError) { response.chunks { |_c| } }
      end
    end
  end

  def test_close_drops_stream_and_preserves_metadata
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
      response = Wreq.get(url)
      streamed = "".b
      response.chunks { |chunk| streamed << chunk }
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

  def test_interrupt_during_buffered_text_decode
    assert_interruptible_buffered_decode("\x80".b, "\u20AC") { |response| response.text("windows-1252") }
  end

  def test_interrupt_during_buffered_json_decode
    assert_interruptible_buffered_decode('"\u0061"', "a") { |response| response.json }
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

  def assert_interruptible_buffered_decode(body, expected)
    raw = "HTTP/1.1 200 OK\r\nContent-Length: #{body.bytesize}\r\nConnection: close\r\n\r\n".b + body
    with_http_server(raw) do |url|
      response = Wreq.get(url)
      assert_equal body, response.bytes

      # The body is cached, so the next blocking point is the native decoder's GVL release.
      interrupt = Interrupt.new("stop decoding")
      returned = false
      raised = assert_raises(Interrupt) do
        Thread.handle_interrupt(Interrupt => :on_blocking) do
          Thread.current.raise(interrupt)
          yield response
          returned = true
        end
      end
      assert_same interrupt, raised
      refute returned, "decode returned before delivering the pending interrupt"
      assert_equal expected, yield(response)
    end
  end

  def with_pending_body_read
    headers = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-Test: pending\r\nConnection: close\r\n\r\n"
    body = Queue.new
    with_multi_http_server(1, headers, pending_body: body) do |url|
      response = Wreq.get(url, timeout: 15)
      reader = Thread.new do
        response.bytes
      rescue Interrupt => error
        error
      end
      Timeout.timeout(5) { Thread.pass until reader.status == "sleep" }
      yield response, reader, url, body
    ensure
      body.close
      reader&.kill
      reader&.join(1)
    end
  end

  def with_http_server(raw_response)
    with_multi_http_server(1, raw_response) { |url| yield url }
  end

  def with_multi_http_server(count, raw_response, pending_body: nil)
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
          socket.write(pending_body.pop.to_s) if pending_body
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
