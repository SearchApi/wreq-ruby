# frozen_string_literal: true

unless defined?(Wreq)
  module Wreq
    # HTTP response object containing status, headers, and body.
    #
    # This class wraps a native Rust implementation providing efficient
    # access to HTTP response data including status codes, headers, body
    # content, and streaming capabilities.
    #
    # A response belongs to the process that received it. Accessing its metadata
    # or body after inheriting it from a parent raises Wreq::ForkError.
    #
    # A successful body read with {#bytes}, {#text}, or {#json} buffers the bytes
    # for repeated reads with any of those methods. Calling {#chunks} on that
    # buffer raises Wreq::MemoryError and leaves the cached bytes available.
    # Starting with {#chunks} consumes the body, even if the block exits early.
    #
    # Status, headers, and other metadata remain available while another thread
    # reads the body and after an interrupted read. If a read is interrupted
    # before the body is buffered, further body reads raise Wreq::MemoryError.
    #
    # @note Fork safety Keep each response in the process that received it.
    #   Issue a new request in the worker instead of carrying a response through
    #   `fork`.
    #
    # @example Basic response handling
    #   response = client.get("https://api.example.com")
    #   puts response.status.as_int  # => 200
    #   puts response.text
    #
    # @example JSON response
    #   response = client.get("https://api.example.com/data")
    #   data = response.json
    #
    # @example Streaming response
    #   response = client.get("https://example.com/large-file")
    #   File.open("download.bin", "wb") do |file|
    #     response.chunks { |chunk| file.write(chunk) }
    #   end
    class Response
      # Get the HTTP status code as an integer.
      #
      # @return [Integer] Status code (e.g., 200, 404, 500)
      # @raise [Wreq::ForkError] if the response belongs to the parent process
      # @example
      #   response.code  # => 200
      def code
      end

      # Get the HTTP status code object.
      #
      # @return [Wreq::StatusCode] Status code wrapper with helper methods
      # @raise [Wreq::ForkError] if the response belongs to the parent process
      # @example
      #   status = response.status
      #   status.success?  # => true
      def status
      end

      # Get the HTTP protocol version used.
      #
      # @return [Wreq::Version] HTTP version (HTTP/1.1, HTTP/2, etc.)
      # @raise [Wreq::ForkError] if the response belongs to the parent process
      # @example
      #   response.version  # => Wreq::Version::HTTP_11
      def version
      end

      # Get the final URL after redirects.
      #
      # @return [String] The final URL
      # @raise [Wreq::ForkError] if the response belongs to the parent process
      # @example
      #   response.url  # => "https://example.com/final-page"
      def url
      end

      # Get the content length if known.
      #
      # @return [Integer, nil] Content length in bytes, or nil if unknown
      # @raise [Wreq::ForkError] if the response belongs to the parent process
      # @example
      #   response.content_length  # => 1024
      def content_length
      end

      # Get the response headers.
      #
      # Header names are case-insensitive. Use {Wreq::Headers#get_all} to get
      # every value when a header appears more than once. Each call returns a
      # fresh, mutable snapshot. Changing that snapshot does not change the
      # response or a later snapshot, and object identity is not guaranteed.
      #
      # @return [Wreq::Headers] Response headers
      # @raise [Wreq::ForkError] if the response belongs to the parent process
      # @example
      #   response.headers.get("content-type")  # => "application/json"
      def headers
      end

      # Get the local socket address.
      #
      # @return [String, nil] Local address (e.g., "127.0.0.1:54321"), or nil
      # @raise [Wreq::ForkError] if the response belongs to the parent process
      # @example
      #   response.local_addr  # => "192.168.1.100:54321"
      def local_addr
      end

      # Get the remote socket address.
      #
      # @return [String, nil] Remote address (e.g., "93.184.216.34:443"), or nil
      # @raise [Wreq::ForkError] if the response belongs to the parent process
      # @example
      #   response.remote_addr  # => "93.184.216.34:443"
      def remote_addr
      end

      # Get cookies parsed from the response's `Set-Cookie` headers.
      #
      # Invalid `Set-Cookie` values are skipped.
      #
      # @return [Array<Wreq::Cookie>] Parsed response cookies
      # @raise [Wreq::ForkError] if the response belongs to the parent process
      # @example
      #   response.cookies.each do |cookie|
      #     puts "#{cookie.name}=#{cookie.value}"
      #   end
      def cookies
      end

      # Get the response bytes as a binary string.
      # @return [String] Response body as binary data
      # @raise [Wreq::ForkError] if the response belongs to the parent process
      # @example
      #   binary_data = response.bytes
      #   puts binary_data.size  # => 1024
      def bytes
      end

      # Decode the response body as UTF-8 text. A leading UTF-8, UTF-16LE, or
      # UTF-16BE byte order mark selects the encoding and is removed from the
      # text. {#bytes} preserves the mark. Without a mark, the charset in
      # Content-Type takes precedence over the supplied default. An unrecognized
      # charset falls back to UTF-8. Invalid byte sequences are replaced with U+FFFD.
      #
      # @param default_encoding [String] Charset to use when Content-Type omits it
      # @return [String] Decoded text in UTF-8
      # @example
      #   html = response.text("ISO-8859-1")
      #   puts html
      # @raise [Wreq::MemoryError] if the response body is no longer available
      # @raise [Wreq::ForkError] if the response belongs to the parent process
      def text(default_encoding = "UTF-8")
      end

      # Parse the response body as JSON.
      #
      # Integral JSON numbers are returned as arbitrary-precision Ruby Integer
      # values. Fractional and exponent-form numbers are returned as Float values.
      #
      # @return [Object] Parsed JSON (Hash, Array, String, Integer, Float, Boolean, nil)
      # @raise [Wreq::DecodingError] if the body contains invalid JSON. The message
      #   includes the final response URL and the parser's reason for the failure.
      # @raise [Wreq::ForkError] if the response belongs to the parent process
      # @example
      #   data = response.json
      #   puts data["key"]
      def json
      end

      # Stream the response body, yielding each chunk to the given block.
      #
      # This method allows you to process large HTTP responses efficiently,
      # by yielding each chunk of the body as it arrives, without loading
      # the entire response into memory.
      # If the block forks, the parent can continue streaming. A child that
      # returns from the block and resumes iteration raises Wreq::ForkError.
      #
      # @return [nil]
      # @yield [chunk] Each chunk of the response body as a binary String
      # @raise [LocalJumpError] if called without a block
      # @raise [Wreq::MemoryError] if the body is already buffered or consumed
      # @raise [Wreq::TimeoutError, Wreq::BodyError, Wreq::ConnectionResetError, Wreq::RequestError]
      #   if streaming fails while reading the response body
      # @raise [Wreq::ForkError] if the response belongs to the parent process
      # @example Save response to file
      #   File.open("output.bin", "wb") do |f|
      #     response.chunks { |chunk| f.write(chunk) }
      #   end
      # @example Count total bytes streamed
      #   total = 0
      #   response.chunks { |chunk| total += chunk.bytesize }
      #   puts "Downloaded #{total} bytes"
      #
      # Exceptions raised inside the block are propagated to the caller.
      def chunks
      end

      # Discard an unread or buffered response body. Repeated calls are safe.
      # Status, headers, and other response metadata remain available.
      # If Ruby interrupts before the unread stream starts closing, the body
      # remains readable unless another caller has closed it.
      #
      # @return [void]
      # @raise [Wreq::ForkError] if the response belongs to the parent process
      # @example
      #   response.close
      def close
      end

      # Return TLS information captured for this response.
      #
      # Returns +nil+ when +tls_info: true+ was not enabled, the response used
      # plain HTTP, or the transport supplied no TLS information. Reading or
      # closing the response body does not discard captured TLS data.
      #
      # @return [Wreq::TlsInfo, nil] TLS information for this response, or +nil+
      #   when unavailable
      # @raise [Wreq::ForkError] if the response belongs to the parent process
      # @example
      #   client = Wreq::Client.new(tls_info: true)
      #   response = client.get("https://example.com")
      #   tls = response.tls_info
      #
      #   if tls
      #     tls.peer_certificate       # => DER-encoded binary String
      #     tls.peer_certificate_chain # => frozen Array of DER binary Strings
      #   end
      def tls_info
      end
    end
  end
end

# ======================== Ruby API Extensions ========================

module Wreq
  class Response
    # Returns the response body as a string.
    #
    # @return [String] Response body text
    # @raise [Wreq::ForkError] if the response belongs to the parent process
    # @example
    #   puts response.to_s
    #   puts response
    #   File.write("page.html", response)
    def to_s
      text
    end

    # Returns a compact string representation for debugging.
    #
    # Format: #<Wreq::Response STATUS content-type="..." body=SIZE>
    #
    # @return [String] Compact formatted response information
    # @raise [Wreq::ForkError] if the response belongs to the parent process
    # @example
    #   p response
    #   # => #<Wreq::Response 200 content-type="application/json" body=456B>
    def inspect
      parts = ["#<Wreq::Response"]

      parts << code.to_s

      if headers.respond_to?(:get)
        content_type = headers.get("content-type")
        parts << "content-type=#{content_type.inspect}" if content_type
      end

      if content_length
        parts << "body=#{format_bytes(content_length)}"
      end

      parts.join(" ") + ">"
    end

    private

    def format_bytes(bytes)
      return "0B" if bytes.zero?

      units = ["B", "KB", "MB", "GB"]
      size = bytes.to_f
      unit_index = 0

      while size >= 1024 && unit_index < units.length - 1
        size /= 1024.0
        unit_index += 1
      end

      if unit_index == 0
        "#{size.to_i}#{units[unit_index]}"
      else
        "#{size.round(1)}#{units[unit_index]}"
      end
    end
  end
end
