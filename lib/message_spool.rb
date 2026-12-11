# frozen_string_literal: true

require "stringio"
require "tempfile"

module ActionMailboxDockerRelay
  # Collects an incoming message without ever holding more than MEMORY_LIMIT
  # bytes of it in RAM. Small messages stay in a String, larger ones spill
  # into an anonymous temp file (O_TMPFILE: never visible in the filesystem,
  # reclaimed by the kernel even if the process dies).
  #
  # Bytes beyond max_size are counted but discarded, so an oversized message
  # costs neither memory nor disk; the caller rejects it via #overflow?.
  class MessageSpool
    MEMORY_LIMIT = 1024 * 1024

    # the first write error (e.g. ENOSPC); the caller answers 451 so the sender retries
    attr_reader :message_bytesize, :error

    def initialize(max_size:, prefix: "")
      @max_size = max_size
      @message_bytesize = 0
      @buffer = String.new(prefix, encoding: Encoding::BINARY, capacity: 64 * 1024)
      @file = nil
    end

    def write(chunk)
      @message_bytesize += chunk.bytesize
      return if overflow? || error

      if @file
        @file.write(chunk)
      else
        @buffer << chunk
        spill! if @buffer.bytesize > MEMORY_LIMIT
      end
    rescue SystemCallError, IOError => e
      # raising here would make the gem answer 500 for every remaining line
      @error = e
      close
    end

    def overflow?
      @message_bytesize > @max_size
    end

    # Total bytes the HTTP body will have (prefix + message).
    def bytesize
      @file ? @file.size : @buffer.bytesize
    end

    # An IO positioned at the start of the body. A File lets Net::HTTP use
    # IO.copy_stream, which turns into sendfile(2) on Linux.
    def to_io
      return StringIO.new(@buffer) unless @file

      @file.rewind
      @file
    end

    # String#clear frees the buffer right away instead of waiting for the GC
    def close
      @file&.close
      @file = nil
      @buffer&.clear
      @buffer = nil
    end

    private

    def spill!
      @file = Tempfile.create(anonymous: true, binmode: true)
      # unbuffered: a full disk fails in #write (=> #error), not later while relaying
      @file.sync = true
      @file.write(@buffer)
      @buffer.clear
      @buffer = nil
    end
  end
end
