#!/usr/bin/env ruby
# frozen_string_literal: true

# based on https://github.com/4commerce-technologies-AG/midi-smtp-server/blob/master/examples/midi-smtp-server-example.rb

require 'midi-smtp-server'
require_relative 'mini_action_mailbox_relayer'
require_relative 'message_spool'

module ActionMailboxDockerRelay
# Server class
  class Server < MidiSmtpServer::Smtpd

    DEFAULT_MAX_MESSAGE_SIZE = 100 * 1024 * 1024
    DEFAULT_MAX_PROCESSINGS = 16
    # message data is moved from the session buffer into the spool in chunks of this size
    FLUSH_THRESHOLD = 64 * 1024
    LINE_BREAK = "\r\n"
    MAX_RECIPIENTS = 1000
    MAX_ADDRESS_LENGTH = 1024
    HOSTNAME = Socket.gethostname.freeze

    attr_accessor :max_message_size
    attr_reader :relayer

    def configure_relay(url:, ingress_password:)
      @relayer = ActionMailbox::Relayer.new(url: url, password: ingress_password)
    end

    # The server runs in CRLF_LEAVE mode so that the original line ending is known here.
    # Lines are then normalized exactly like CRLF_ENSURE did (all CRs dropped, CRLF
    # appended), but DATA only ends on exactly "." CRLF following a CRLF-terminated line.
    # Any other lone "." (e.g. "\n.\n", ".\n") is kept as message content, so a
    # message cannot smuggle a second SMTP transaction past a stricter upstream MTA.
    def process_line(session, line, line_break)
      crlf = line_break == LINE_BREAK
      previous_crlf = session.fetch(:previous_crlf, true)
      session[:previous_crlf] = crlf
      # the raw line was exactly "." CRLF (".\r\r\n" arrives here as ".\r")
      terminator = line == "." && crlf && previous_crlf
      line.delete!("\r")
      if session[:cmd_sequence] == :CMD_DATA && line == "." && !terminator
        # dot-stuffed form of "." so the gem keeps it as content
        line = +".."
      end
      super(session, line, LINE_BREAK)
    end

    def on_mail_from_event(_ctx, mail_from_data)
      raise MidiSmtpServer::Smtpd501Exception if mail_from_data.bytesize > MAX_ADDRESS_LENGTH

      nil
    end

    def on_rcpt_to_event(ctx, rcpt_to_data)
      raise MidiSmtpServer::Smtpd501Exception if rcpt_to_data.bytesize > MAX_ADDRESS_LENGTH
      raise MidiSmtpServer::Smtpd452Exception if ctx[:envelope][:to].size >= MAX_RECIPIENTS

      nil
    end

    # midi-smtp-server appends every DATA line (plus CRLF) to ctx[:message][:data]
    # and calls this hook. Instead of letting the whole mail pile up in that
    # String, move it into the spool once it exceeds FLUSH_THRESHOLD.
    # The trailing CRLF stays behind, so the gem's final chomp! still strips
    # exactly the last line break and ctx[:message][:data] is never empty
    # (which would re-trigger on_message_data_start_event).
    def on_message_data_receiving_event(ctx)
      data = ctx[:message][:data]
      return if data.bytesize < FLUSH_THRESHOLD

      chunk = data.byteslice(0, data.bytesize - LINE_BREAK.bytesize)
      spool_for(ctx).write(chunk)
      chunk.clear
      data.replace(LINE_BREAK)
    end

    # get each message after DATA <message> .
    def on_message_data_event(ctx)
      # Output for debug
      logger.debug("mail received at: [#{ctx[:server][:local_ip]}:#{ctx[:server][:local_port]}] from: #{ctx[:envelope][:from]} for recipient(s): #{ctx[:envelope][:to]}...")

      spool = spool_for(ctx)
      spool.write(ctx[:message][:data])
      ctx[:message][:data].clear

      if spool.overflow?
        logger.warn("Mail from: #{ctx[:envelope][:from]} for recipient(s): #{ctx[:envelope][:to]} rejected: #{spool.message_bytesize} bytes exceed MAX_MESSAGE_SIZE of #{max_message_size} bytes")
        raise MidiSmtpServer::Smtpd552Exception
      end

      result = relayer.relay(spool)
      logger.info("Mail from: #{ctx[:envelope][:from]} for recipient(s): #{ctx[:envelope][:to]}")

      case
      when result.success?
        logger.debug("SUCCESS: #{result.message}")
      when result.transient_failure?
        logger.warn("TRANSIENT FAILURE: #{result.message}")
      else
        logger.error("UNKNOWN FAILURE: #{result.message}")
      end

      # Only accept the mail once the ingress has it: a 451 makes the sending server
      # keep the mail and retry later instead of considering it delivered.
      raise MidiSmtpServer::Smtpd451Exception unless result.success?
    ensure
      release_spool(ctx)
    end

    # Reverse DNS is disabled (see main), which saves a lookup per connection; the
    # greeting keeps showing the host name, as it did with reverse lookups enabled.
    def on_connect_event(ctx)
      ctx[:server][:local_response] = "#{HOSTNAME} says welcome!"
      ctx[:server][:helo_response] = "#{HOSTNAME} at your service!"
      super
    end

    # client vanished in the middle of DATA
    def on_disconnect_event(ctx)
      release_spool(ctx)
      super
    end

    def on_logging_event(_ctx, severity, msg, err: nil)
      super
      if err
        @logger_protected.error(err.inspect)
        # the gem's log formatter calls msg.chomp, so only Strings may be logged; passing
        # the exception itself raised NoMethodError and killed the session without a reply
        @logger_protected.debug(err.backtrace.join("\n")) if err.backtrace
      end
    end

    private

    def spool_for(ctx)
      ctx[:message][:spool] ||= begin
        prefix = ctx[:envelope][:to].map { |to| "X-Original-To: #{to}\n" }.join
        MessageSpool.new(max_size: max_message_size, prefix: prefix)
      end
    end

    def release_spool(ctx)
      ctx[:message]&.delete(:spool)&.close
    end
  end

  def self.positive_integer_env(name, default)
    value = ENV.fetch(name, "").strip
    return default if value.empty?

    Integer(value, 10).tap { |int| raise ArgumentError unless int.positive? }
  rescue ArgumentError
    puts "#{name} must be a positive integer"
    exit 113
  end

  def self.main
    $stdout.sync = true

    url, password = ENV.values_at("URL", "INGRESS_PASSWORD")

    if !url || url.length == 0
      puts "URL is required"
      exit 111
    end
    if !password || password.length == 0
      puts "INGRESS_PASSWORD is required"
      exit 112
    end

    hosts = ENV.fetch("HOSTS", "0.0.0.0")
    ports = ENV.fetch("PORTS", "2525")
    logger_severity = Logger::SEV_LABEL.index ENV.fetch("LOG_LEVEL", "WARN").upcase # WARN if not present, DEBUG if wrong/unkown

    max_message_size = positive_integer_env("MAX_MESSAGE_SIZE", Server::DEFAULT_MAX_MESSAGE_SIZE)
    max_processings = positive_integer_env("MAX_PROCESSINGS", Server::DEFAULT_MAX_PROCESSINGS)
    max_connections = positive_integer_env("MAX_CONNECTIONS", nil)
    max_processings = [max_processings, max_connections].min if max_connections

    server = ActionMailboxDockerRelay::Server.new hosts: hosts, ports: ports, logger_severity: logger_severity,
                                                  max_processings: max_processings, max_connections: max_connections,
                                                  do_dns_reverse_lookup: false, crlf_mode: :CRLF_LEAVE
    server.configure_relay(url: url, ingress_password: password)
    server.max_message_size = max_message_size


    # save flag for Ctrl-C pressed
    flag_status_ctrl_c_pressed = false

    # try to gracefully shutdown on Ctrl-C
    trap('INT') do
      # print an empty line right after ^C
      puts
      # notify flag about Ctrl-C was pressed
      flag_status_ctrl_c_pressed = true
      # signal exit to app
      exit 0
    end

    # Output for debug
    server.logger.warn("Starting ActionMailboxDockerRelayServer [based on MidiSmtpServer #{MidiSmtpServer::VERSION::STRING}|#{MidiSmtpServer::VERSION::DATE}] relaying to #{url}")

    # setup exit code
    at_exit do
      # check to shutdown connection
      if server
        # Output for debug
        server.logger.warn('Ctrl-C interrupted, exit now...') if flag_status_ctrl_c_pressed
        # info about shutdown
        server.logger.info('Shutdown ActionMailboxDockerRelayServer...')
        # stop all threads and connections gracefully
        server.stop
      end
      # Output for debug
      server.logger.warn('ActionMailboxDockerRelayServer down!')
    end

    # Start the server
    server.start

    # Run on server forever
    server.join
  end

  main if __FILE__ == $0
end

