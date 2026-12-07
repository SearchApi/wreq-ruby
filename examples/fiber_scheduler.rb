#!/usr/bin/env ruby
# frozen_string_literal: true

# Demonstrates non-blocking Fiber::Scheduler concurrency, block streaming, and
# native cancellation with wreq-ruby on a single Ruby OS thread.
#
# In production, pair wreq-ruby with a real epoll/kqueue/io_uring scheduler
# such as the `async` gem (`gem install async`). When `async` is unavailable,
# this script falls back to a tiny IO.select-based Fiber::Scheduler so it can
# run without external dependencies.

require_relative "../lib/wreq"

# Minimal single-thread Fiber::Scheduler fallback used only when the `async`
# gem is not installed. Do not use IO.select like this in production.
class MinimalSelectScheduler
  def initialize
    @readable = {}
    @timers = []
    @ready = []
  end

  def fiber(&block)
    fiber = Fiber.new(blocking: false, &block)
    @ready << fiber
    fiber
  end

  def io_wait(io, _events, timeout)
    fiber = Fiber.current
    @readable[io] = fiber
    timer = timeout ? [now + timeout, fiber] : nil
    @timers << timer if timer
    Fiber.yield
  ensure
    @readable.delete(io) if @readable[io] == fiber
    @timers.delete(timer) if timer
  end

  def kernel_sleep(duration = nil)
    fiber = Fiber.current
    timer = duration ? [now + duration, fiber] : nil
    @timers << timer if timer
    Fiber.yield
  ensure
    @timers.delete(timer) if timer
  end

  def block(_blocker, timeout = nil)
    fiber = Fiber.current
    timer = timeout ? [now + timeout, fiber] : nil
    @timers << timer if timer
    Fiber.yield
  ensure
    @timers.delete(timer) if timer
  end

  def unblock(_blocker, fiber)
    @ready << fiber if fiber.alive? && !@ready.include?(fiber)
  end

  def fiber_interrupt(fiber, exception)
    @readable.delete_if { |_, waiting| waiting == fiber }
    @timers.reject! { |_, waiting| waiting == fiber }
    @ready.delete(fiber)
    fiber.raise(exception) if fiber.alive?
  end

  def close
    until @ready.empty? && @readable.empty? && @timers.empty?
      while (fiber = @ready.shift)
        fiber.resume if fiber.alive?
      end

      due, @timers = @timers.partition { |deadline, _| deadline <= now }
      due.each { |_, fiber| @ready << fiber if fiber.alive? && !@ready.include?(fiber) }
      next unless @ready.empty?
      break if @readable.empty? && @timers.empty?

      timeout = @timers.map { |deadline, _| [deadline - now, 0.0].max }.min
      if @readable.empty?
        sleep(timeout) if timeout && timeout > 0
        next
      end

      ready_r, = IO.select(@readable.keys, nil, nil, timeout || 0.05)
      ready_r&.each do |io|
        fiber = @readable.delete(io)
        @ready << fiber if fiber&.alive? && !@ready.include?(fiber)
      end
    end
  end

  private

  def now
    Process.clock_gettime(Process::CLOCK_MONOTONIC)
  end
end

def run_with_async(client)
  puts "Using Async scheduler (recommended for production)"

  started = Process.clock_gettime(Process::CLOCK_MONOTONIC)
  Sync do |parent|
    # 1. Concurrent buffered requests sharing one client on a single OS thread.
    tasks = 4.times.map do |idx|
      parent.async do
        resp = client.get("https://httpbin.io/delay/1", query: {worker: idx})
        puts "  [worker #{idx}] status=#{resp.code} bytes=#{resp.bytes.bytesize}"
      end
    end

    # 2. Block streaming runs concurrently alongside buffered requests.
    stream_task = parent.async do
      chunks = 0
      client.get("https://httpbin.io/stream/3") do |resp|
        resp.chunks { |_chunk| chunks += 1 }
      end
      puts "  [stream] received #{chunks} chunk(s)"
    end

    # 3. Native cancellation aborts the underlying Tokio task and closes the socket.
    slow_task = parent.async do
      client.get("https://httpbin.io/delay/10")
    ensure
      puts "  [slow] task stopped cleanly"
    end

    parent.async do
      sleep 0.3
      slow_task.stop
    end

    tasks.each(&:wait)
    stream_task.wait
    slow_task.wait
  end

  elapsed = Process.clock_gettime(Process::CLOCK_MONOTONIC) - started
  puts "Finished in #{elapsed.round(2)}s (4x 1s delays overlapped on 1 thread)"
end

def run_with_fallback_scheduler(client)
  puts "`async` gem not installed; using minimal IO.select fallback scheduler"

  cancelled_error = Class.new(StandardError)
  scheduler = MinimalSelectScheduler.new
  started = Process.clock_gettime(Process::CLOCK_MONOTONIC)

  Fiber.set_scheduler(scheduler)
  begin
    # 1. Concurrent buffered requests sharing one client on a single OS thread.
    4.times do |idx|
      Fiber.schedule do
        resp = client.get("https://httpbin.io/delay/1", query: {worker: idx})
        puts "  [worker #{idx}] status=#{resp.code} bytes=#{resp.bytes.bytesize}"
      end
    end

    # 2. Block streaming runs concurrently alongside buffered requests.
    Fiber.schedule do
      chunks = 0
      client.get("https://httpbin.io/stream/3") do |resp|
        resp.chunks { |_chunk| chunks += 1 }
      end
      puts "  [stream] received #{chunks} chunk(s)"
    end

    # 3. Native cancellation via Fiber::Scheduler#fiber_interrupt aborts Tokio.
    slow_fiber = Fiber.schedule do
      client.get("https://httpbin.io/delay/10")
    rescue cancelled_error
      puts "  [slow] fiber cancelled cleanly"
    end

    Fiber.schedule do
      sleep 0.3
      scheduler.fiber_interrupt(slow_fiber, cancelled_error.new("stop"))
    end
  ensure
    Fiber.set_scheduler(nil)
  end

  elapsed = Process.clock_gettime(Process::CLOCK_MONOTONIC) - started
  puts "Finished in #{elapsed.round(2)}s (4x 1s delays overlapped on 1 thread)"
end

client = Wreq::Client.new(timeout: 15)

begin
  require "async"
  run_with_async(client)
rescue LoadError
  run_with_fallback_scheduler(client)
end
