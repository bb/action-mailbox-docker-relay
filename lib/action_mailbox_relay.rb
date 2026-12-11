#!/usr/bin/env ruby
# frozen_string_literal: true

# based on https://github.com/4commerce-technologies-AG/midi-smtp-server/blob/master/examples/midi-smtp-server-example.rb

require 'midi-smtp-server'
require_relative 'mini_action_mailbox_relayer'
require_relative 'message_spool'

module ActionMailboxDockerRelay
  class Server < MidiSmtpServer::Smtpd
    DEFAULT_MAX_MESSAGE_SIZE = 100 * 1024 * 1024
    DEFAULT_MAX_PROCESSINGS = 16
    DEFAULT_MAX_CONNECTIONS = 100
    # message data is moved from the session buffer into the spool in chunks of this size
    FLUSH_THRESHOLD = 64 * 1024
    LINE_BREAK = "\r\n"
    MAX_RECIPIENTS = 1000
    MAX_ADDRESS_LENGTH = 1024
    HOSTNAME = Socket.gethostname.freeze

    # all other options are passed on to MidiSmtpServer::Smtpd
    def initialize(relayer:, max_message_size:, **options)
      @relayer = relayer
      @max_message_size = max_message_size
      super(**options)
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
      logger.debug("mail received at: [#{ctx[:server][:local_ip]}:#{ctx[:server][:local_port]}] from: #{ctx[:envelope][:from]} for recipient(s): #{ctx[:envelope][:to]}...")

      spool = spool_for(ctx)
      spool.write(ctx[:message][:data])
      ctx[:message][:data].clear

      if spool.error
        logger.error("Unable to spool message: #{spool.error.message}")
        raise MidiSmtpServer::Smtpd451Exception
      end
      if spool.overflow?
        logger.warn("Mail from: #{ctx[:envelope][:from]} for recipient(s): #{ctx[:envelope][:to]} rejected: #{spool.message_bytesize} bytes exceed MAX_MESSAGE_SIZE of #{max_message_size} bytes")
        raise MidiSmtpServer::Smtpd552Exception
      end

      result = relayer.relay(spool)
      logger.info("Mail from: #{ctx[:envelope][:from]} for recipient(s): #{ctx[:envelope][:to]}")

      if result.success?
        logger.debug("SUCCESS: #{result.message}")
      else
        logger.warn("TRANSIENT FAILURE: #{result.message}")
        # Only accept the mail once the ingress has it: a 451 makes the sending server
        # keep the mail and retry later instead of considering it delivered.
        raise MidiSmtpServer::Smtpd451Exception
      end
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

    # The gem already logs "message (class)" for every error. Add the backtrace of
    # unexpected errors at debug level; SMTP replies and client aborts need none.
    # (Only Strings may be logged: the gem's formatter calls msg.chomp.)
    def on_logging_event(_ctx, severity, msg, err: nil)
      super
      return unless severity == Logger::ERROR && err&.backtrace && !err.is_a?(MidiSmtpServer::SmtpdException)

      @logger_protected.debug(err.backtrace.join("\n"))
    end

    private

    attr_reader :relayer, :max_message_size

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

  # username => the content type and URL path suffix of a known ingress
  KNOWN_INGRESSES = {
    "actionmailbox" => ["message/rfc822", "/rails/action_mailbox/relay/inbound_emails"],
    "laravel-mailbox" => ["message/rfc2822", "/mailcare"]
  }.freeze

  # Startup warnings for settings a known ingress would reject (with 415, 302 or 404).
  def self.warnings(username, content_type, path)
    expected_type, expected_path = KNOWN_INGRESSES[username]
    if expected_type.nil?
      return [] if KNOWN_INGRESSES.values.any? { |type, _| type == content_type }

      return ["Unknown CONTENT_TYPE #{content_type}: Rails expects message/rfc822, Laravel Mailbox message/rfc2822"]
    end

    warnings = []
    warnings << "INGRESS_USERNAME #{username} expects CONTENT_TYPE #{expected_type}, not #{content_type}" if content_type != expected_type
    warnings << "INGRESS_USERNAME #{username} expects a URL ending in #{expected_path}, not #{path}" unless path.end_with?(expected_path)
    warnings
  end

  def self.positive_integer_env(name, default)
    value = ENV.fetch(name, "").strip
    return default if value.empty?

    # digits only, as in the Rust version: Integer() alone would also accept "1_000"
    raise ArgumentError unless value.match?(/\A\+?\d+\z/)

    Integer(value, 10).tap { |int| raise ArgumentError unless int.positive? }
  rescue ArgumentError
    puts "#{name} must be a positive integer"
    exit 113
  end

  def self.main
    $stdout.sync = true

    url, password = ENV.values_at("URL", "INGRESS_PASSWORD")

    if url.to_s.empty?
      puts "URL is required"
      exit 111
    end
    if password.to_s.empty?
      puts "INGRESS_PASSWORD is required"
      exit 112
    end
    uri = URI(url) rescue nil
    unless uri.is_a?(URI::HTTP) && !uri.host.to_s.empty?
      puts "Invalid URL #{url}: needs http:// or https:// and a host"
      exit 1
    end

    username = ENV.fetch("INGRESS_USERNAME", "")
    username = "actionmailbox" if username.empty?
    content_type = ENV.fetch("CONTENT_TYPE", "")
    content_type = KNOWN_INGRESSES.dig(username, 0) || "message/rfc822" if content_type.empty?
    # visible ASCII only, as the Rust version's header check
    unless content_type.match?(/\A[\t\x20-\x7e]*\z/)
      puts "Invalid CONTENT_TYPE: #{content_type.inspect}"
      exit 1
    end

    hosts = ENV.fetch("HOSTS", "0.0.0.0")
    ports = ENV.fetch("PORTS", "2525")
    logger_severity = Logger::SEV_LABEL.index ENV.fetch("LOG_LEVEL", "WARN").upcase # WARN if not present, DEBUG if wrong/unknown

    max_message_size = positive_integer_env("MAX_MESSAGE_SIZE", Server::DEFAULT_MAX_MESSAGE_SIZE)
    max_processings = positive_integer_env("MAX_PROCESSINGS", Server::DEFAULT_MAX_PROCESSINGS)
    # waiting connections hold a thread each: cap them so a flood gets 421 instead
    max_connections = positive_integer_env("MAX_CONNECTIONS", [Server::DEFAULT_MAX_CONNECTIONS, max_processings].max)
    max_processings = [max_processings, max_connections].min

    server = Server.new(relayer: ActionMailbox::Relayer.new(url: url, username: username, password: password,
                                                                  content_type: content_type),
                        max_message_size: max_message_size,
                        hosts: hosts, ports: ports, logger_severity: logger_severity,
                        max_processings: max_processings, max_connections: max_connections,
                        do_dns_reverse_lookup: false, crlf_mode: :CRLF_LEAVE)

    # Ctrl-C: print an empty line right after ^C and exit gracefully through at_exit
    ctrl_c_pressed = false
    trap('INT') do
      puts
      ctrl_c_pressed = true
      exit 0
    end
    # docker stop: as PID 1, Ruby cannot end itself by the signal and would exit with 1
    trap('TERM') { exit 0 }

    # an empty path is "/" in the Rust version
    warnings(username, content_type, uri.path.empty? ? "/" : uri.path).each { server.logger.warn(_1) }
    server.logger.warn("Starting ActionMailboxDockerRelayServer [based on MidiSmtpServer #{MidiSmtpServer::VERSION::STRING}|#{MidiSmtpServer::VERSION::DATE}] relaying to #{url}")

    # stop all threads and connections gracefully
    at_exit do
      server.logger.warn('Ctrl-C interrupted, exit now...') if ctrl_c_pressed
      server.logger.info('Shutdown ActionMailboxDockerRelayServer...')
      server.stop
      server.logger.warn('ActionMailboxDockerRelayServer down!')
    end

    server.start
    server.join
  end

  main if __FILE__ == $0
end

