# frozen_string_literal: true

require "test_helper"
require "socket"
require "timeout"

class FiberSchedulerTest < Minitest::Test
  class StopFiber < StandardError; end

  # Minimal Fiber::Scheduler backed by IO.select for testing non-blocking
  # concurrency and native Fiber cancellation without external gems.
  class SelectScheduler
    attr_reader :io_wait_count, :block_count, :fiber_spawn_count, :waited_fds

    def initialize
      @readable = {}
      @writable = {}
      @timers = []
      @blocked = {}
      @ready = []
      @io_wait_count = 0
      @block_count = 0
      @fiber_spawn_count = 0
      @waited_fds = {}
    end

    def fiber(&block)
      @fiber_spawn_count += 1
      fiber = Fiber.new(blocking: false, &block)
      @ready << fiber
      fiber
    end

    def io_wait(io, events, timeout)
      @io_wait_count += 1
      @waited_fds[io.fileno] = true
      fiber = Fiber.current
      @readable[io] = fiber if (events & IO::READABLE) != 0
      @writable[io] = fiber if (events & IO::WRITABLE) != 0
      timer = timeout ? [monotonic_now + timeout, fiber] : nil
      @timers << timer if timer
      Fiber.yield
    ensure
      @readable.delete(io) if @readable[io] == fiber
      @writable.delete(io) if @writable[io] == fiber
      @timers.delete(timer) if timer
    end

    def kernel_sleep(duration = nil)
      fiber = Fiber.current
      timer = duration ? [monotonic_now + duration, fiber] : nil
      @timers << timer if timer
      Fiber.yield
    ensure
      @timers.delete(timer) if timer
    end

    def block(blocker, timeout = nil)
      @block_count += 1
      fiber = Fiber.current
      @blocked[fiber] = blocker
      timer = timeout ? [monotonic_now + timeout, fiber] : nil
      @timers << timer if timer
      Fiber.yield
    ensure
      @blocked.delete(fiber)
      @timers.delete(timer) if timer
    end

    def unblock(_blocker, fiber)
      @blocked.delete(fiber)
      @ready << fiber if fiber.alive? && !@ready.include?(fiber)
    end

    def fiber_interrupt(fiber, exception)
      @readable.delete_if { |_, waiting| waiting == fiber }
      @writable.delete_if { |_, waiting| waiting == fiber }
      @timers.reject! { |_, waiting| waiting == fiber }
      @blocked.delete(fiber)
      @ready.delete(fiber)
      fiber.raise(exception) if fiber.alive?
    end

    def cancel(fiber, exception_class, message)
      fiber_interrupt(fiber, exception_class.new(message))
    end

    def close
      until @ready.empty? && @readable.empty? && @writable.empty? && @timers.empty?
        while (fiber = @ready.shift)
          fiber.resume if fiber.alive?
        end

        now = monotonic_now
        due, pending = @timers.partition { |deadline, _| deadline <= now }
        @timers = pending
        due.each do |_, fiber|
          @ready << fiber if fiber.alive? && !@ready.include?(fiber)
        end
        next unless @ready.empty?

        break if @readable.empty? && @writable.empty? && @timers.empty?

        timeout = @timers.map { |deadline, _| [deadline - monotonic_now, 0.0].max }.min
        if @readable.empty? && @writable.empty?
          sleep(timeout) if timeout && timeout > 0
          next
        end

        r_ios = @readable.keys.reject(&:closed?)
        w_ios = @writable.keys.reject(&:closed?)
        if r_ios.empty? && w_ios.empty?
          @readable.clear
          @writable.clear
          next
        end

        ready_r, ready_w = IO.select(r_ios, w_ios, nil, timeout || 0.05)
        ready_r&.each do |io|
          fiber = @readable.delete(io)
          @ready << fiber if fiber&.alive? && !@ready.include?(fiber)
        end
        ready_w&.each do |io|
          fiber = @writable.delete(io)
          @ready << fiber if fiber&.alive? && !@ready.include?(fiber)
        end
      end
    end

    private

    def monotonic_now
      Process.clock_gettime(Process::CLOCK_MONOTONIC)
    end
  end

  def test_concurrent_buffered_requests_run_in_parallel_on_single_thread
    worker_count = 6
    delay = 0.15

    with_delayed_server(worker_count, delay) do |base_url|
      client = Wreq::Client.new(no_proxy: true, timeout: 5)
      results = {}
      scheduler_ref = nil

      started = Process.clock_gettime(Process::CLOCK_MONOTONIC)
      run_with_scheduler do |scheduler|
        scheduler_ref = scheduler
        worker_count.times do |idx|
          Fiber.schedule do
            resp = client.get("#{base_url}#{idx}")
            results[idx] = [resp.code, resp.text]
          end
        end
      end
      elapsed = Process.clock_gettime(Process::CLOCK_MONOTONIC) - started

      expected = worker_count.times.each_with_object({}) { |i, h| h[i] = [200, "worker-#{i}"] }
      assert_equal expected, results
      assert_operator scheduler_ref.block_count, :>=, worker_count - 1,
        "Expected Follower Fibers to suspend via Fiber::Scheduler#block"
      assert_equal worker_count, scheduler_ref.fiber_spawn_count,
        "Expected Leader-Follower reactor to spawn zero auxiliary dispatcher Fibers"
      assert_operator scheduler_ref.io_wait_count, :>=, 1,
        "Expected Leader Fiber to wait on the shared wake pipe"
      assert_equal 1, scheduler_ref.waited_fds.size,
        "Expected all concurrent Fibers on a thread to share one wake pipe fd"
      assert_operator elapsed, :<, worker_count * delay * 0.75,
        "Expected #{worker_count} x #{delay}s requests to overlap concurrently, took #{elapsed.round(3)}s"
    end
  end

  def test_high_concurrency_fibers_share_single_wake_pipe_and_hide_reactor_ivar
    worker_count = 48
    delay = 0.08

    with_delayed_server(worker_count, delay) do |base_url|
      client = Wreq::Client.new(no_proxy: true, timeout: 5)
      results = {}
      scheduler_ref = nil

      run_with_scheduler do |scheduler|
        scheduler_ref = scheduler
        worker_count.times do |idx|
          Fiber.schedule do
            results[idx] = client.get("#{base_url}#{idx}").text
          end
        end
      end

      assert_equal worker_count, results.size
      worker_count.times { |idx| assert_equal "worker-#{idx}", results[idx] }
      assert_equal 1, scheduler_ref.waited_fds.size,
        "Expected #{worker_count} concurrent Fibers to share exactly one wake pipe fd"
      refute_includes Thread.current.instance_variables.map(&:to_s), "__wreq_fiber_reactor"
      refute_includes Thread.current.thread_variables.map(&:to_s), "__wreq_fiber_reactor"
      # Wrapping FiberReactor in an anonymous class must never touch ::Object's allocator.
      assert_instance_of Object, Object.new
    end
  end

  def test_fiber_cancellation_aborts_in_flight_request_and_closes_socket
    with_hanging_server do |url, accepted, closed|
      client = Wreq::Client.new(no_proxy: true, timeout: 60)
      caught = nil

      run_with_scheduler do |scheduler|
        request_fiber = Fiber.schedule do
          client.get(url)
        rescue StopFiber => error
          caught = error
        end

        Fiber.schedule do
          sleep 0.01 while accepted.empty?
          accepted.pop
          scheduler.cancel(request_fiber, StopFiber, "cancelled by scheduler")
        end
      end

      assert_instance_of StopFiber, caught
      assert_equal "cancelled by scheduler", caught.message
      assert_equal :closed, Timeout.timeout(3) { closed.pop },
        "Aborting the Fiber should cancel the Tokio task and close the server socket"
    end
  end

  def test_fiber_cancellation_preserves_ruby_interrupt
    with_hanging_server do |url, accepted, closed|
      client = Wreq::Client.new(no_proxy: true, timeout: 60)
      caught = nil

      run_with_scheduler do |scheduler|
        request_fiber = Fiber.schedule do
          client.get(url)
        rescue Interrupt => error
          caught = error
        end

        Fiber.schedule do
          sleep 0.01 while accepted.empty?
          accepted.pop
          scheduler.cancel(request_fiber, Interrupt, "fiber interrupt")
        end
      end

      assert_instance_of Interrupt, caught
      assert_equal "fiber interrupt", caught.message
      assert_equal :closed, Timeout.timeout(3) { closed.pop }
    end
  end

  def test_serial_fiber_requests_skip_block_and_extra_fibers
    with_delayed_server(5, 0.02) do |base_url|
      client = Wreq::Client.new(no_proxy: true, timeout: 5)
      results = []
      scheduler_ref = nil

      run_with_scheduler do |scheduler|
        scheduler_ref = scheduler
        Fiber.schedule do
          5.times do |idx|
            results << client.get("#{base_url}#{idx}").text
          end
        end
      end

      assert_equal 5.times.map { |i| "worker-#{i}" }, results
      assert_equal 1, scheduler_ref.fiber_spawn_count,
        "Serial Fiber requests must not spawn any auxiliary dispatcher Fiber"
      assert_equal 0, scheduler_ref.block_count,
        "Serial Leader Fiber should wait directly on io_wait without block/unblock"
      assert_equal 1, scheduler_ref.waited_fds.size
      assert_operator scheduler_ref.io_wait_count, :>=, 1
    end
  end

  def test_cancelling_active_leader_hands_off_to_surviving_followers
    follower_count = 4
    with_hanging_server do |hang_url, accepted, closed|
      with_delayed_server(follower_count, 0.12) do |delay_base_url|
        client = Wreq::Client.new(no_proxy: true, timeout: 5)
        leader_error = nil
        follower_results = {}

        Timeout.timeout(5) do
          run_with_scheduler do |scheduler|
            # First Fiber claims LeaderState::Active and suspends in io_wait_readable.
            leader_fiber = Fiber.schedule do
              client.get(hang_url)
            rescue StopFiber => error
              leader_error = error
            end

            # Subsequent Fibers suspend as Followers in Fiber::Scheduler#block.
            follower_count.times do |idx|
              Fiber.schedule do
                follower_results[idx] = client.get("#{delay_base_url}#{idx}").text
              end
            end

            Fiber.schedule do
              sleep 0.01 while accepted.empty?
              accepted.pop
              scheduler.cancel(leader_fiber, StopFiber, "leader cancelled")
            end
          end
        end

        assert_instance_of StopFiber, leader_error
        assert_equal "leader cancelled", leader_error.message
        assert_equal :closed, Timeout.timeout(3) { closed.pop }
        expected = follower_count.times.each_with_object({}) { |i, h| h[i] = "worker-#{i}" }
        assert_equal expected, follower_results,
          "Cancelling the active Leader must hand off leadership so surviving Followers finish"
      end
    end
  end

  def test_streaming_upload_and_download_run_concurrently_on_single_thread
    with_chunked_echo_server do |url|
      client = Wreq::Client.new(no_proxy: true, timeout: 5)
      sender = Wreq::BodySender.new(2)
      chunks = []
      status = nil

      Timeout.timeout(5) do
        run_with_scheduler do
          # Small channel capacity (2) with 12 chunks would deadlock on a single
          # thread if BodySender#push, Client#post, or Response#chunks blocked
          # the OS thread instead of yielding to the Fiber::Scheduler.
          Fiber.schedule do
            12.times { |i| sender.push("chunk-#{i}\n") }
            sender.close
          end

          Fiber.schedule do
            status = client.post(url, body: sender, headers: {"Content-Type" => "text/plain"}) do |resp|
              resp.chunks { |chunk| chunks << chunk }
              resp.code
            end
          end
        end
      end

      assert_equal 200, status
      body = chunks.join
      12.times { |i| assert_includes body, "chunk-#{i}\n" }
    end
  end

  def test_fiber_cancellation_during_streaming_chunks_closes_stream_and_preserves_metadata
    with_stalled_chunked_server do |url, closed|
      client = Wreq::Client.new(no_proxy: true, timeout: 60)
      received = []
      escaped = nil
      caught = nil
      got_first = false

      run_with_scheduler do |scheduler|
        stream_fiber = Fiber.schedule do
          client.get(url) do |resp|
            escaped = resp
            resp.chunks do |chunk|
              received << chunk
              got_first = true
            end
          end
        rescue StopFiber => error
          caught = error
        end

        Fiber.schedule do
          sleep 0.01 until got_first
          sleep 0.02
          scheduler.cancel(stream_fiber, StopFiber, "stop stream")
        end
      end

      assert_equal ["first\n"], received
      assert_instance_of StopFiber, caught
      assert_equal "stop stream", caught.message
      assert_equal 200, escaped.code
      assert_raises(Wreq::MemoryError) { escaped.bytes }
      assert_raises(Wreq::MemoryError) { escaped.chunks { |_c| } }
      assert_equal :closed, Timeout.timeout(3) { closed.pop }
    end
  end

  def test_repeated_fiber_cancellations_clean_up_handles_across_gc
    iterations = 25

    with_multi_hanging_server(iterations) do |url, accepted|
      client = Wreq::Client.new(no_proxy: true, timeout: 60)
      cancelled = 0

      run_with_scheduler do |scheduler|
        iterations.times do
          request_fiber = Fiber.schedule do
            client.get(url)
          rescue StopFiber
            cancelled += 1
          end

          Fiber.schedule do
            sleep 0.005 while accepted.empty?
            accepted.pop
            scheduler.cancel(request_fiber, StopFiber, "cancel")
          end
        end
      end

      assert_equal iterations, cancelled
    end

    3.times { GC.start(full_mark: true, immediate_sweep: true) }
    GC.compact if GC.respond_to?(:compact)

    with_delayed_server(1, 0.01) do |base_url|
      client = Wreq::Client.new(no_proxy: true, timeout: 5)
      body = nil
      run_with_scheduler do
        Fiber.schedule { body = client.get("#{base_url}0").text }
      end
      assert_equal "worker-0", body
    end
  end

  def test_blocking_fiber_uses_thread_path_even_when_scheduler_is_set
    with_delayed_server(1, 0.01) do |base_url|
      client = Wreq::Client.new(no_proxy: true, timeout: 5)
      waits = nil
      body = nil

      run_with_scheduler do |scheduler|
        body = Fiber.new(blocking: true) { client.get("#{base_url}0").text }.resume
        waits = scheduler.io_wait_count + scheduler.block_count
      end

      assert_equal "worker-0", body
      assert_equal 0, waits, "Blocking fibers should bypass Fiber::Scheduler"
    end
  end

  private

  def run_with_scheduler
    scheduler = SelectScheduler.new
    Fiber.set_scheduler(scheduler)
    begin
      yield scheduler
    ensure
      Fiber.set_scheduler(nil)
    end
  end

  def with_delayed_server(count, delay)
    server = TCPServer.new("127.0.0.1", 0)
    port = server.addr[1]
    handlers = []
    accept_thread = Thread.new do
      count.times do
        socket = server.accept
        handlers << Thread.new(socket) do |conn|
          request_line = conn.gets
          while (line = conn.gets)
            break if line == "\r\n"
          end
          id = request_line.to_s.split(" ")[1].to_s.delete_prefix("/")
          sleep delay
          body = "worker-#{id}"
          conn.write(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: #{body.bytesize}\r\nConnection: close\r\n\r\n#{body}"
          )
        rescue IOError, SystemCallError
          nil
        ensure
          conn.close unless conn.closed?
        end
      end
    rescue IOError, SystemCallError
      nil
    ensure
      server.close unless server.closed?
    end
    accept_thread.report_on_exception = false

    yield "http://127.0.0.1:#{port}/"
  ensure
    server&.close unless server&.closed?
    accept_thread&.join(5)
    handlers.each { |t| t.join(5) }
  end

  def with_hanging_server
    server = TCPServer.new("127.0.0.1", 0)
    port = server.addr[1]
    accepted = Queue.new
    closed = Queue.new

    thread = Thread.new do
      socket = server.accept
      begin
        while (line = socket.gets)
          break if line == "\r\n"
        end
        accepted << true
        socket.read(1)
      rescue IOError, SystemCallError
        nil
      ensure
        closed << :closed
        socket.close unless socket.closed?
      end
    rescue IOError, SystemCallError
      nil
    ensure
      server.close unless server.closed?
    end
    thread.report_on_exception = false

    yield "http://127.0.0.1:#{port}/", accepted, closed
  ensure
    server&.close unless server&.closed?
    thread&.join(5)
  end

  def with_multi_hanging_server(count)
    server = TCPServer.new("127.0.0.1", 0)
    port = server.addr[1]
    accepted = Queue.new
    handlers = []

    accept_thread = Thread.new do
      count.times do
        socket = server.accept
        handlers << Thread.new(socket) do |conn|
          while (line = conn.gets)
            break if line == "\r\n"
          end
          accepted << true
          conn.read(1)
        rescue IOError, SystemCallError
          nil
        ensure
          conn.close unless conn.closed?
        end
      end
    rescue IOError, SystemCallError
      nil
    ensure
      server.close unless server.closed?
    end
    accept_thread.report_on_exception = false

    yield "http://127.0.0.1:#{port}/", accepted
  ensure
    server&.close unless server&.closed?
    accept_thread&.join(5)
    handlers.each { |t| t.join(5) }
  end

  def with_chunked_echo_server
    server = TCPServer.new("127.0.0.1", 0)
    port = server.addr[1]

    thread = Thread.new do
      socket = server.accept
      begin
        while (line = socket.gets)
          break if line == "\r\n"
        end

        received = "".b
        loop do
          size_line = socket.gets
          break unless size_line
          size = size_line.strip.to_i(16)
          break if size == 0
          received << socket.read(size)
          socket.read(2) # trailing CRLF
        end

        socket.write("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
        received.each_line do |line|
          socket.write("#{line.bytesize.to_s(16)}\r\n#{line}\r\n")
          socket.flush
        end
        socket.write("0\r\n\r\n")
      rescue IOError, SystemCallError
        nil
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

  def with_stalled_chunked_server
    server = TCPServer.new("127.0.0.1", 0)
    port = server.addr[1]
    closed = Queue.new

    thread = Thread.new do
      socket = server.accept
      begin
        while (line = socket.gets)
          break if line == "\r\n"
        end
        socket.write("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
        chunk = "first\n"
        socket.write("#{chunk.bytesize.to_s(16)}\r\n#{chunk}\r\n")
        socket.flush
        socket.read(1)
      rescue IOError, SystemCallError
        nil
      ensure
        closed << :closed
        socket.close unless socket.closed?
      end
    rescue IOError, SystemCallError
      nil
    ensure
      server.close unless server.closed?
    end
    thread.report_on_exception = false

    yield "http://127.0.0.1:#{port}/", closed
  ensure
    server&.close unless server&.closed?
    thread&.join(5)
  end
end
