# frozen_string_literal: true

unless defined?(Wreq)
  module Wreq
    # A reusable proxy rule for a client or a single request.
    #
    # {.http} and {.https} select the destination scheme. The URL specifies
    # how to connect to the proxy itself. A request rule is checked first.
    # If it excludes the destination or its scheme does not match, the client
    # still checks its own proxy settings, including any system defaults.
    #
    # An unsupported proxy scheme may be ignored and allow a direct connection,
    # even when construction succeeds. On `1.3.2.x`, use lowercase SOCKS schemes
    # such as `socks5://`.
    #
    # On `1.3.2.x`, HTTP/2 forwarding of `http://` requests omits proxy
    # authentication and custom proxy headers. Set `http1_only: true` on the
    # client if the forward proxy requires these headers. A request with
    # `version: Wreq::Version::HTTP_2` overrides the client setting.
    #
    # @example Send HTTPS requests through an HTTP proxy
    #   proxy = Wreq::Proxy.https(
    #     "http://proxy.example:8080",
    #     custom_http_headers: {"X-Route" => "reports"},
    #     exclusion: "internal.example, 192.168.0.0/16"
    #   )
    #   client = Wreq::Client.new(proxy: proxy)
    #   client.get("https://example.com")
    class Proxy
      # Route both HTTP and HTTPS destinations through this proxy.
      # A URL passed directly to `proxy:` is shorthand for this method
      # with all options omitted.
      #
      # @param url [String] Proxy server URL with a supported scheme.
      # @param options [Hash] Optional keywords, all defaulting to nil.
      # @option options [String, nil] :username Proxy username. Supply both
      #   username and password for Basic authentication.
      # @option options [String, nil] :password Proxy password.
      # @option options [String, nil] :custom_http_auth Complete
      #   `Proxy-Authorization` value. Mutually exclusive with username and password.
      # @option options [Wreq::Headers, Hash, Enumerable, nil] :custom_http_headers
      #   Headers copied when the rule is created. For HTTPS tunnels these go
      #   on CONNECT. For plain HTTP a proxy may forward them to the origin.
      # @option options [String, nil] :exclusion Comma-separated destination
      #   domains (including subdomains), IP addresses or CIDR ranges to skip.
      #   IP rules match literal addresses in the URL, without a DNS lookup.
      # @return [Wreq::Proxy]
      # @raise [ArgumentError] for unknown, duplicate or conflicting keywords
      #   or an incomplete username and password pair
      # @raise [TypeError] for an invalid URL or credential type
      # @raise [Wreq::BuilderError] for a malformed URL or an invalid header
      # @raise [Wreq::DecodingError] if the URL contains invalid UTF-8
      def self.all(url, **options)
      end

      # Route only HTTP destinations through this proxy.
      # @param (see .all)
      # @option (see .all)
      # @return [Wreq::Proxy]
      # @raise (see .all)
      def self.http(url, **options)
      end

      # Route only HTTPS destinations through this proxy.
      # @param (see .all)
      # @option (see .all)
      # @return [Wreq::Proxy]
      # @raise (see .all)
      def self.https(url, **options)
      end

      # Connect through a Unix domain socket. Available only on Unix.
      # @param path [String, #to_path] Path to the socket.
      # @return [Wreq::Proxy]
      # @raise [TypeError] if the path cannot be converted to a String
      # @raise [ArgumentError] if the path contains a null byte
      def self.unix(path)
      end
    end
  end
end
