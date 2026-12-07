# frozen_string_literal: true

require "test_helper"
require "rbconfig"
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

  def test_unblock_unwind_still_drains_remaining_ready_followers
    follower_count = 4
    scheduler_class = Class.new(SelectScheduler) do
      attr_reader :raised_once

      def initialize
        super
        @raised_once = false
        @delay_next_wake = true
      end

      def io_wait(io, events, timeout)
        result = super
        # Give all follower tasks time to enqueue into the same ready_buf batch.
        if @delay_next_wake
          @delay_next_wake = false
          sleep 0.06
        end
        result
      end

      def unblock(blocker, fiber)
        super
        unless @raised_once
          @raised_once = true
          raise StopFiber, "cancelled during unblock"
        end
      end
    end

    with_hanging_server do |hang_url, accepted, closed|
      with_delayed_server(follower_count, 0.01) do |delay_base_url|
        client = Wreq::Client.new(no_proxy: true, timeout: 5)
        leader_error = nil
        follower_results = {}
        scheduler = scheduler_class.new

        Timeout.timeout(5) do
          Fiber.set_scheduler(scheduler)
          begin
            Fiber.schedule do
              client.get(hang_url)
            rescue StopFiber => error
              leader_error = error
            end

            follower_count.times do |idx|
              Fiber.schedule do
                follower_results[idx] = client.get("#{delay_base_url}#{idx}").text
              end
            end

            # Ensure the hanging request actually opened before responses arrive.
            Fiber.schedule { sleep 0.005 while accepted.empty? }
          ensure
            Fiber.set_scheduler(nil)
          end
        end

        assert scheduler.raised_once
        assert_instance_of StopFiber, leader_error
        assert_equal "cancelled during unblock", leader_error.message
        assert_equal :closed, Timeout.timeout(3) { closed.pop }
        expected = follower_count.times.each_with_object({}) { |i, h| h[i] = "worker-#{i}" }
        assert_equal expected, follower_results,
          "All remaining completed followers in ready_buf must still be unblocked"
      end
    end
  end

  def test_cancelling_promoted_follower_hands_off_to_next_follower
    scheduler_class = Class.new(SelectScheduler) do
      attr_accessor :intercept_promotion
      attr_reader :promoted_fiber

      def unblock(blocker, fiber)
        if @intercept_promotion && @promoted_fiber.nil?
          @promoted_fiber = fiber
          @intercept_promotion = false
          @blocked.delete(fiber)
          # Cancel the promoted follower before it ever resumes to assume leadership.
          fiber_interrupt(fiber, StopFiber.new("promoted cancelled"))
          return
        end
        super
      end
    end

    with_gated_server(3) do |base_url, accepted, gates|
      client = Wreq::Client.new(no_proxy: true, timeout: 5)
      results = {}
      errors = {}
      scheduler = scheduler_class.new

      Timeout.timeout(5) do
        Fiber.set_scheduler(scheduler)
        begin
          3.times do |idx|
            Fiber.schedule do
              results[idx] = client.get("#{base_url}#{idx}").text
            rescue StopFiber => error
              errors[idx] = error.message
            end
          end

          Fiber.schedule do
            sleep 0.005 while accepted.size < 3
            # Release Leader (0) first so its disarm promotes either follower 1 or 2.
            scheduler.intercept_promotion = true
            gates[0] << true
            sleep 0.005 while scheduler.promoted_fiber.nil?
            # Release both follower sockets; whichever survived must complete.
            gates[1] << true
            gates[2] << true
          end
        ensure
          Fiber.set_scheduler(nil)
        end
      end

      assert_equal "worker-0", results[0]
      assert_equal 1, errors.size, "Expected exactly the promoted follower to be cancelled"
      assert_equal ["promoted cancelled"], errors.values
      survivor = ([1, 2] - errors.keys).first
      assert_equal "worker-#{survivor}", results[survivor],
        "Cancelling a promoted follower must hand leadership off to the remaining follower"
    end
  end

  def test_throw_jump_tag_preserves_payload_while_handing_off_leadership
    scheduler_class = Class.new(SelectScheduler) do
      attr_accessor :throw_on_leader_wake

      def io_wait(io, events, timeout)
        super
        if @throw_on_leader_wake
          @throw_on_leader_wake = false
          throw :bail_out, :preserved_payload
        end
      end

      def unblock(blocker, fiber)
        # Internally raise/rescue during handoff to ensure rb_ensure shields ec->errinfo.
        begin
          raise "internal noise"
        rescue
          nil
        end
        super
      end
    end

    with_gated_server(2) do |base_url, accepted, gates|
      client = Wreq::Client.new(no_proxy: true, timeout: 5)
      caught_tag = nil
      follower_body = nil
      scheduler = scheduler_class.new

      Timeout.timeout(5) do
        Fiber.set_scheduler(scheduler)
        begin
          Fiber.schedule do
            caught_tag = catch(:bail_out) do
              client.get("#{base_url}0").text
            end
          end

          Fiber.schedule do
            follower_body = client.get("#{base_url}1").text
          end

          Fiber.schedule do
            sleep 0.005 while accepted.size < 2
            scheduler.throw_on_leader_wake = true
            gates[1] << true
          end
        ensure
          Fiber.set_scheduler(nil)
        end
      end

      assert_equal :preserved_payload, caught_tag
      assert_equal "worker-1", follower_body
    end
  end

  def test_multiple_threads_run_independent_schedulers_and_clean_up_on_gc
    thread_count = 4
    fibers_per_thread = 4

    with_delayed_server(thread_count * fibers_per_thread, 0.04) do |base_url|
      client = Wreq::Client.new(no_proxy: true, timeout: 5)

      threads = thread_count.times.map do |tid|
        Thread.new do
          local = {}
          fd_count = nil
          run_with_scheduler do |scheduler|
            fibers_per_thread.times do |fid|
              id = (tid * fibers_per_thread) + fid
              Fiber.schedule do
                local[id] = client.get("#{base_url}#{id}").text
              end
            end
            fd_count = scheduler
          end
          [local, fd_count.waited_fds.size]
        end
      end

      combined = {}
      threads.each do |th|
        local, waited_fd_count = th.value
        assert_equal 1, waited_fd_count
        combined.merge!(local)
      end
      threads.clear

      expected = (thread_count * fibers_per_thread).times.each_with_object({}) do |i, h|
        h[i] = "worker-#{i}"
      end
      assert_equal expected, combined
    end

    3.times { GC.start(full_mark: true, immediate_sweep: true) }
    GC.compact if GC.respond_to?(:compact)
  end

  def test_transfer_based_scheduler_runs_concurrent_requests
    transfer_scheduler_class = Class.new do
      attr_reader :waited_fds

      def initialize
        @loop_fiber = Fiber.current
        @readable = {}
        @ready = []
        @waited_fds = {}
      end

      def fiber(&block)
        f = Fiber.new(blocking: false) do
          block.call
        ensure
          @loop_fiber.transfer if Fiber.current != @loop_fiber && @loop_fiber.alive?
        end
        @ready << f
        f
      end

      def io_wait(io, _events, _timeout)
        @waited_fds[io.fileno] = true
        @readable[io] = Fiber.current
        @loop_fiber.transfer
      ensure
        @readable.delete(io) if @readable[io] == Fiber.current
      end

      def block(_blocker, _timeout = nil)
        @loop_fiber.transfer
      end

      def unblock(_blocker, fiber)
        @ready << fiber if fiber.alive? && !@ready.include?(fiber)
      end

      def kernel_sleep(duration = nil)
        sleep(duration) if duration
      end

      def fiber_interrupt(fiber, exception)
        @readable.delete_if { |_, waiting| waiting == fiber }
        @ready.delete(fiber)
        fiber.raise(exception) if fiber.alive?
      end

      def close
        until @ready.empty? && @readable.empty?
          while (fiber = @ready.shift)
            fiber.transfer if fiber.alive?
          end
          break if @readable.empty?

          ready_r, = IO.select(@readable.keys, nil, nil, 0.05)
          ready_r&.each do |io|
            fiber = @readable.delete(io)
            @ready << fiber if fiber&.alive? && !@ready.include?(fiber)
          end
        end
      end
    end

    worker_count = 6
    delay = 0.08
    with_delayed_server(worker_count, delay) do |base_url|
      client = Wreq::Client.new(no_proxy: true, timeout: 5)
      results = {}
      scheduler = transfer_scheduler_class.new

      started = Process.clock_gettime(Process::CLOCK_MONOTONIC)
      Fiber.set_scheduler(scheduler)
      begin
        worker_count.times do |idx|
          Fiber.schedule do
            results[idx] = client.get("#{base_url}#{idx}").text
          end
        end
      ensure
        Fiber.set_scheduler(nil)
      end
      elapsed = Process.clock_gettime(Process::CLOCK_MONOTONIC) - started

      expected = worker_count.times.each_with_object({}) { |i, h| h[i] = "worker-#{i}" }
      assert_equal expected, results
      assert_equal 1, scheduler.waited_fds.size
      assert_operator elapsed, :<, worker_count * delay * 0.75
    end
  end

  def test_fork_after_fiber_request_rejects_child_and_keeps_parent_reactor_working
    skip "fork is not supported on this platform" unless Process.respond_to?(:fork)

    with_delayed_server(2, 0.01) do |base_url|
      script = <<~RUBY
        require "wreq"

        class MiniScheduler
          def initialize
            @readable = {}
            @ready = []
          end
          def fiber(&block)
            f = Fiber.new(blocking: false, &block)
            @ready << f
            f
          end
          def io_wait(io, _events, _timeout)
            @readable[io] = Fiber.current
            Fiber.yield
          end
          def block(_blocker, _timeout = nil)
            Fiber.yield
          end
          def unblock(_blocker, fiber)
            @ready << fiber if fiber.alive?
          end
          def kernel_sleep(duration = nil)
            sleep(duration) if duration
          end
          def fiber_interrupt(fiber, exception)
            @readable.delete_if { |_, f| f == fiber }
            fiber.raise(exception) if fiber.alive?
          end
          def close
            until @ready.empty? && @readable.empty?
              while (f = @ready.shift)
                f.resume if f.alive?
              end
              break if @readable.empty?
              ready_r, = IO.select(@readable.keys, nil, nil, 0.05)
              ready_r&.each do |io|
                f = @readable.delete(io)
                @ready << f if f&.alive?
              end
            end
          end
        end

        def run_once(client, url)
          out = nil
          Fiber.set_scheduler(MiniScheduler.new)
          begin
            Fiber.schedule { out = client.get(url).text }
          ensure
            Fiber.set_scheduler(nil)
          end
          out
        end

        base_url = ARGV.fetch(0)
        client = Wreq::Client.new(no_proxy: true, timeout: 5)
        abort "parent pre-fork failed" unless run_once(client, "\#{base_url}0") == "worker-0"

        pid = fork do
          begin
            run_once(Wreq::Client.new(no_proxy: true, timeout: 5), "\#{base_url}1")
            abort "missing Wreq::ForkError"
          rescue Wreq::ForkError
            3.times { GC.start(full_mark: true, immediate_sweep: true) }
            exit! 0
          end
        end

        _, status = Process.wait2(pid)
        abort "child failed: \#{status.inspect}" unless status.success?
        abort "parent post-fork failed" unless run_once(client, "\#{base_url}1") == "worker-1"
        puts "ok"
      RUBY

      lib_dir = File.expand_path("../lib", __dir__)
      output = Timeout.timeout(10) do
        IO.popen([RbConfig.ruby, "-I#{lib_dir}", "-e", script, base_url], err: %i[child out], &:read)
      end
      assert $?.success?, "Subprocess failed: #{output}"
      assert_equal "ok", output.strip
    end
  end

  private

  def with_gated_server(count)
    server = TCPServer.new("127.0.0.1", 0)
    port = server.addr[1]
    accepted = Queue.new
    gates = Array.new(count) { Queue.new }
    handlers = []

    accept_thread = Thread.new do
      count.times do
        socket = server.accept
        handlers << Thread.new(socket) do |conn|
          request_line = conn.gets
          while (line = conn.gets)
            break if line == "\r\n"
          end
          id = request_line.to_s.split(" ")[1].to_s.delete_prefix("/").to_i
          accepted << id
          gates[id].pop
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

    yield "http://127.0.0.1:#{port}/", accepted, gates
  ensure
    gates&.each { |g| g << true if g.empty? }
    server&.close unless server&.closed?
    accept_thread&.join(5)
    handlers.each { |t| t.join(5) }
  end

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
