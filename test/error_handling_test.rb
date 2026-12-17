require "test_helper"
require "open3"
require "socket"
require "timeout"

class ErrorHandlingTest < Minitest::Test
  def test_interrupt_error_stays_outside_standard_error
    assert_equal Interrupt, Wreq::InterruptError.superclass
    refute_operator Wreq::InterruptError, :<, StandardError
  end

  def test_request_interruption_raises_interrupt_error
    request_thread = nil
    with_hanging_server do |url, received|
      request_thread = Thread.new do
        Wreq.get(url, timeout: 60)
      rescue Interrupt, StandardError => error
        error
      end
      request_thread.report_on_exception = false

      Timeout.timeout(5) { received.pop }
      request_thread.wakeup

      assert request_thread.join(5), "Interrupted request thread should stop"

      error = request_thread.value
      assert_instance_of Wreq::InterruptError, error
      refute_kind_of StandardError, error
    end
  ensure
    request_thread&.kill
    request_thread&.join(1)
  end

  def test_first_request_does_not_look_up_wrapped_classes
    lib_dir = File.expand_path("../lib", __dir__)
    script = File.expand_path("scripts/request_classes.rb", __dir__)
    _stdout, stderr, status = Open3.capture3(RbConfig.ruby, "-I", lib_dir, script)

    assert status.success?, "subprocess failed with #{status.inspect}: #{stderr}"
    refute_match(/panicked|Jump\(Fatal\)/, stderr)
  end

  def test_thread_exit_during_url_conversion_prevents_sending_the_request
    server = TCPServer.new("127.0.0.1", 0)
    client = Wreq::Client.new(no_proxy: true, timeout: 2)
    # Cancel from another thread while the native method is converting its URL.
    url = Object.new
    url.define_singleton_method(:to_str) do
      request_thread = Thread.current
      Thread.new { request_thread.exit }.join
      "http://127.0.0.1:#{server.addr[1]}/"
    end

    worker = Thread.new { client.get(url) }
    assert worker.join(5), "Cancelled request should stop before connecting"
    assert_nil worker.value
    assert_equal :wait_readable, server.accept_nonblock(exception: false)
  ensure
    worker&.kill
    worker&.join(1)
    server&.close
  end

  def test_thread_exit_while_waiting_for_a_response_runs_cleanup
    worker = nil
    cleaned_up = false
    with_hanging_server do |url, received|
      client = Wreq::Client.new(no_proxy: true, timeout: 60)
      worker = Thread.new do
        client.get(url)
      ensure
        cleaned_up = true
      end

      Timeout.timeout(5) { received.pop }
      worker.exit

      assert worker.join(5), "Cancelled request should stop without waiting for the response"
      assert_nil worker.value
      assert cleaned_up
    end
  ensure
    worker&.kill
    worker&.join(1)
  end

  def test_network_error_handling
    # Try to connect to a non-existent domain
    response = Wreq.get("https://definitely-not-a-real-domain-12345.com")
    flunk "Expected network error but got response: #{response.code}"
  rescue => e
    assert_instance_of Wreq::ConnectionError, e
    # Network errors should be caught and wrapped appropriately
  end

  def test_invalid_url_handling
    # Invalid URL format
    response = Wreq.get("not-a-valid-url")
    flunk "Expected URL error but got response: #{response.code}"
  rescue => e
    assert_instance_of Wreq::BuilderError, e
  end

  def test_http_error_status_codes
    # These should not raise errors, just return responses with error codes
    [400, 401, 403, 404, 500, 502, 503].each do |status_code|
      response = Wreq.get("#{HTTPBIN_URL}/status/#{status_code}")
      assert_equal status_code, response.code
      # Should not raise an exception for HTTP error codes
    end
  end

  def test_timeout_handling
    # Test timeout with a delay that should definitely cause timeout

    # Request with a very short timeout that should fail
    response = Wreq.get("#{HTTPBIN_URL}/delay/10", timeout: 1)
    # If we get here, the request didn't timeout (unexpected)
    flunk "Expected timeout error but got response: #{response.code}"
  rescue => e
    # Timeout error is expected
    assert_instance_of Wreq::TimeoutError, e
    # Could also check error message contains timeout-related keywords
  end

  def test_invalid_json_response
    # Get a non-JSON response and try to parse as JSON
    response = Wreq.get("#{HTTPBIN_URL}/html")
    assert_equal 200, response.code

    # Should raise an error when trying to parse HTML as JSON
    begin
      response.json
    rescue => e
      assert_instance_of Wreq::DecodingError, e
    end
  end

  def test_empty_response_json
    response = Wreq.get("#{HTTPBIN_URL}/status/204")
    assert_equal 204, response.code
    assert_equal "", response.text

    # Empty body should raise error when parsing as JSON
    begin
      response.json
    rescue => e
      assert_instance_of Wreq::DecodingError, e
    end
  end

  def test_proxy_error_handling
    invalid_proxies = [
      "http://invalid.proxy:8080",
      "https://invalid.proxy:8080",
      "socks4://invalid.proxy:8080",
      "socks4a://invalid.proxy:8080",
      "socks5://invalid.proxy:8080",
      "socks5h://invalid.proxy:8080"
    ]
    target_urls = ["https://example.com", "http://example.com"]

    invalid_proxies.each do |proxy|
      target_urls.each do |url|
        Wreq.get(url, proxy: proxy, timeout: 5)
        flunk "Expected proxy connection error but got response"
      rescue => e
        assert(
          e.is_a?(Wreq::ProxyConnectionError) || e.is_a?(Wreq::RequestError),
          "Expected ProxyConnectionError or RequestError, got #{e.class}: #{e.message}"
        )
      end
    end
  end

  def test_proxy_tcp_connect_timeout_keeps_proxy_error
    skip "Requires a stalled TCP handshake from a full loopback accept queue" unless RUBY_PLATFORM.include?("linux") || Gem.win_platform?

    with_stalled_tcp_listener do |port|
      %w[http socks5h].each do |scheme|
        client = Wreq::Client.new(proxy: "#{scheme}://127.0.0.1:#{port}", connect_timeout: 1, timeout: 5)
        start = Process.clock_gettime(Process::CLOCK_MONOTONIC)

        error = assert_raises(Wreq::ProxyConnectionError, "#{scheme} proxy TCP deadline") do
          client.get("https://127.0.0.1:443/")
        end
        assert_instance_of Wreq::ProxyConnectionError, error
        assert_operator Process.clock_gettime(Process::CLOCK_MONOTONIC) - start, :>=, 0.9,
          "#{scheme} proxy should time out, not fail immediately"
      end
    end
  end

  private

  def with_stalled_tcp_listener
    sockets = []
    listener = Socket.new(:INET, :STREAM)
    listener.bind(Socket.sockaddr_in(0, "127.0.0.1"))
    listener.listen(0)
    address = listener.local_address

    # Leave the accept queue full and verify a subsequent dial stays pending.
    pending = 8.times.any? do
      socket = Socket.new(:INET, :STREAM)
      sockets << socket
      socket.connect_nonblock(address, exception: false) == :wait_writable &&
        IO.select(nil, [socket], nil, 0.2).nil?
    end
    assert pending, "Expected a stalled TCP handshake on the loopback fixture"
    yield address.ip_port
  ensure
    sockets.each(&:close)
    listener&.close
  end

  def with_hanging_server
    server = TCPServer.new("127.0.0.1", 0)
    received = Queue.new
    thread = Thread.new do
      socket = server.accept
      socket.gets("\r\n\r\n")
      received << true
      sleep
    rescue IOError, SystemCallError
      nil
    ensure
      socket&.close unless socket&.closed?
    end
    thread.report_on_exception = false

    yield "http://127.0.0.1:#{server.addr[1]}/", received
  ensure
    server&.close unless server&.closed?
    thread&.kill
    thread&.join(1)
  end
end
