#!/usr/bin/env ruby

require_relative "../lib/wreq"

# Make a streaming request with a block; the stream closes automatically on exit
client = Wreq::Client.new

puts "\n=== Streaming Response Body ==="
client.get("https://httpbin.io/stream/20") do |response|
  response.chunks do |chunk|
    puts chunk
    sleep 0.1 # Simulate processing time
  end
end
