# frozen_string_literal: true

require "wreq"
require_relative "../support/tls_server"

def exercise_requests
  # The first wrap used to call Object.const_get with a fallible unwrap.
  # Observe the lookup directly instead of racing Thread#exit against it.
  lookups = []
  Object.define_singleton_method(:const_get) do |name, *args|
    lookups << name if name.to_s.start_with?("Wreq::")
    super(name, *args)
  end

  Wreq::BodySender.new.close
  TlsTestServer.with_connection(request_count: 2) do |url, _|
    jar = Wreq::Jar.new
    jar.add(Wreq::Cookie.new("name", "value"), url)
    client = Wreq::Client.new(
      emulation: Wreq::Emulation.new, cookie_provider: jar, tls_info: true,
      verify: false, http1_only: true, no_proxy: true, timeout: 5
    )

    2.times do
      response = client.get(url)
      abort "unexpected status" unless response.status.success?
      abort "missing TLS info" unless response.tls_info
      abort "unexpected headers" unless response.headers["content-length"] == "2"
      abort "unexpected body" unless response.text == "ok"
    end
  end

  abort "class lookups after require: #{lookups.join(", ")}" unless lookups.empty?
end

if Process.respond_to?(:fork)
  pid = fork { exercise_requests }
  abort "forked worker failed" unless Process.wait2(pid).last.success?
end

exercise_requests
