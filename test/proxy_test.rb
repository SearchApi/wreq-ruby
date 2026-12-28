# frozen_string_literal: true

require "test_helper"
require "socket"
require "tmpdir"
require_relative "support/ca_tls_server"

class ProxyTest < Minitest::Test
  def test_http_proxy_sends_headers_and_basic_auth_for_a_module_request
    request = capture_request do |url|
      headers = Wreq::Headers.new(x_route: "original")
      proxy = Wreq::Proxy.http(url, username: "user", password: "pass", custom_http_headers: headers)
      headers[:x_route] = "changed"

      Wreq.get("http://example.test/path", proxy: proxy, timeout: 5)
    end

    assert_match %r{\AGET http://example\.test/path HTTP/1\.1\r\n}, request
    assert_match(/^x-route: original\r$/i, request)
    assert_match(/^proxy-authorization: Basic dXNlcjpwYXNz\r$/i, request)
  end

  def test_https_rule_only_sends_proxy_headers_on_connect
    connect = capture_request do |url|
      proxy = Wreq::Proxy.https(url, custom_http_auth: "Bearer test", custom_http_headers: {x_route: "proxy"})
      client = Wreq::Client.new(proxy: proxy, ca_pem: CaTlsServer::CA_PEM, http1_only: true, timeout: 5)
      origin = client.get("https://localhost/path").text

      assert_match %r{\AGET /path HTTP/1\.1\r\n}, origin
      refute_match(/proxy-authorization|x-route/i, origin)
    end

    assert_match %r{\ACONNECT localhost:443 HTTP/1\.1\r\n}, connect
    assert_match(/^proxy-authorization: Bearer test\r$/i, connect)
    assert_match(/^x-route: proxy\r$/i, connect)
  end

  def test_http_destination_can_use_a_tls_proxy
    request = capture_request(tls: true) do |url|
      client = Wreq::Client.new(ca_pem: CaTlsServer::CA_PEM, no_proxy: true, timeout: 5)
      proxy = Wreq::Proxy.http(url, custom_http_headers: {"X-Route" => "secure"})
      client.get("http://example.test/path", proxy: proxy)
    end

    assert_match %r{\AGET http://example\.test/path HTTP/1\.1\r\n}, request
    assert_match(/^x-route: secure\r$/i, request)
  end

  def test_excluded_ips_and_unmatched_schemes_go_direct
    proxies = [
      Wreq::Proxy.all("http://proxy.invalid", exclusion: "example.test, 127.0.0.0/8"),
      Wreq::Proxy.https("http://proxy.invalid")
    ]
    proxies.each do |proxy|
      request = capture_request do |url|
        Wreq::Client.new(proxy: proxy, timeout: 5).get("#{url}/direct")
      end
      assert_match %r{\AGET /direct HTTP/1\.1\r\n}, request
    end
  end

  def test_request_exclusions_fall_back_to_client_proxy
    routes = {
      "example.test" => "client",
      "sub.example.test" => "client",
      "127.0.0.1" => "client",
      "otherexample.test" => "request"
    }
    routes.each do |host, route|
      request = capture_request do |url|
        default = Wreq::Proxy.all(url, custom_http_headers: {x_route: "client"})
        proxy = Wreq::Proxy.all(url, exclusion: ".example.test, 127.0.0.1", custom_http_headers: {x_route: "request"})
        client = Wreq::Client.new(proxy: default, timeout: 5)
        client.get("http://#{host}/", proxy: proxy)
      end
      assert_includes request, "GET http://#{host}/ HTTP/1.1"
      assert_match(/^x-route: #{route}\r$/i, request, host)
    end
  end

  def test_unix_proxy
    if Gem.win_platform?
      refute_respond_to Wreq::Proxy, :unix
      return
    end

    Dir.mktmpdir("proxy", "/tmp") do |dir|
      path = File.join(dir, "proxy.sock")
      request = capture_request(server: UNIXServer.new(path)) do
        Wreq.get("http://example.test/path", proxy: Wreq::Proxy.unix(path), timeout: 5)
      end
      assert_match %r{\AGET /path HTTP/1\.1\r\n}, request
    end
  end

  def test_proxy_validation
    url = "http://proxy.example:8080"
    assert_raises(Wreq::BuilderError) { Wreq::Proxy.all("invalid://") }
    assert_raises(ArgumentError) { Wreq::Proxy.http(url, unknown: true) }
    assert_raises(ArgumentError) { Wreq::Proxy.all(url, username: "user") }
    assert_raises(ArgumentError) { Wreq::Proxy.all(url, password: "pass") }
    assert_raises(ArgumentError) do
      Wreq::Proxy.all(url, username: "user", password: "pass", custom_http_auth: "Bearer test")
    end
    assert_raises(ArgumentError) { Wreq::Client.new(proxy: Wreq::Proxy.all(url), no_proxy: true) }
    error = assert_raises(Wreq::BuilderError) { Wreq::Proxy.https(url, custom_http_auth: "bad\nvalue") }
    assert_includes error.message, ":custom_http_auth"
    error = assert_raises(Wreq::BuilderError) { Wreq::Proxy.all(url, custom_http_headers: {"bad name" => "value"}) }
    assert_includes error.message, ":custom_http_headers"
    assert_raises(Wreq::BuilderError) { Wreq::Proxy.all(url, custom_http_headers: [Object.new]) }
    assert_raises(Wreq::BuilderError) { Wreq::Proxy.all(url, custom_http_headers: {x_route: Object.new}) }
  end

  def test_proxy_header_coercion_preserves_ruby_control_flow
    url = "http://proxy.example:8080"
    interrupt = Interrupt.new("stop")
    value = Object.new
    value.define_singleton_method(:to_str) { raise interrupt }
    error = assert_raises(Interrupt) { Wreq::Proxy.all(url, custom_http_headers: {x_route: value}) }
    assert_same interrupt, error

    pair = Object.new
    pair.define_singleton_method(:to_ary) { throw :skip_header, :skipped }
    assert_equal :skipped, catch(:skip_header) { Wreq::Proxy.all(url, custom_http_headers: [pair]) }
  end

  def test_proxy_header_coercion_allows_thread_exit
    value = Object.new
    value.define_singleton_method(:to_str) { Thread.exit }
    thread = Thread.new do
      Wreq::Proxy.all("http://proxy.example:8080", custom_http_headers: {x_route: value})
    rescue Wreq::BuilderError
      :rescued
    end
    assert_nil thread.value
  end

  def test_request_proxy_preserves_string_coercion_and_errors
    request = capture_request do |url|
      source = Object.new
      source.define_singleton_method(:to_str) { url }
      Wreq.get("http://example.test/", "proxy" => source, "timeout" => 5)
    end
    assert_includes request, "GET http://example.test/ HTTP/1.1"

    error = assert_raises(TypeError) { Wreq.get("invalid", proxy: Object.new) }
    assert_includes error.message, ":proxy"
    error = assert_raises(Wreq::BuilderError) { Wreq.get("invalid", proxy: "invalid://") }
    assert_includes error.message, ":proxy"
  end

  private

  # Echo the origin request as the body so we can check both sides of a CONNECT tunnel.
  def capture_request(server: TCPServer.new("127.0.0.1", 0), tls: false)
    worker = Thread.new do
      socket = server.accept
      socket = accept_tls(socket) if tls
      request = socket.gets("\r\n\r\n")
      body = request
      if request.start_with?("CONNECT ")
        socket.write("HTTP/1.1 200 Connection Established\r\n\r\n")
        socket = accept_tls(socket)
        body = socket.gets("\r\n\r\n")
      end
      socket.write("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: #{body.bytesize}\r\n\r\n#{body}")
      request
    ensure
      socket&.close
    end
    url = "#{tls ? "https" : "http"}://127.0.0.1:#{server.addr[1]}" if server.is_a?(TCPServer)
    yield url
    worker.value
  ensure
    worker&.kill&.join
    server.close
  end

  def accept_tls(socket)
    context = OpenSSL::SSL::SSLContext.new
    context.cert = CaTlsServer::SERVER_CERT
    context.key = CaTlsServer::SERVER_KEY
    ssl = OpenSSL::SSL::SSLSocket.new(socket, context)
    ssl.sync_close = true
    ssl.accept
  end
end
