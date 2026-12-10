# frozen_string_literal: true

# This file is based on https://github.com/rails/rails/blob/main/actionmailbox/lib/action_mailbox/relayer.rb
# Changes: the body is streamed from an IO (see MessageSpool) instead of a String, and HTTP connections
# are kept alive in a small pool shared by all SMTP sessions instead of opening one per message.

require_relative "version"
require "net/http"
require "uri"

module ActionMailbox
  class Relayer
    class Result < Struct.new(:status_code, :message)
      def success?
        !failure?
      end

      def failure?
        transient_failure? || permanent_failure?
      end

      def transient_failure?
        status_code.start_with?("4.")
      end

      def permanent_failure?
        status_code.start_with?("5.")
      end
    end

    CONTENT_TYPE = "message/rfc822"
    USER_AGENT   = "action-mailbox-docker-relay v#{ActionMailboxDockerRelay.version} https://github.com/bb/action-mailbox-docker-relay"

    attr_reader :uri, :username, :password

    def initialize(url:, username: "actionmailbox", password:)
      @uri, @username, @password = URI(url), username, password
      @authorization = "Basic #{["#{username}:#{password}"].pack("m0")}".freeze
      @idle = Thread::Queue.new
    end

    # source: a String, or anything responding to #to_io and #bytesize (e.g. MessageSpool)
    def relay(source)
      case response = post(source)
      when Net::HTTPSuccess
        Result.new "2.0.0", "Successfully relayed message to ingress"
      when Net::HTTPUnauthorized
        Result.new "4.7.0", "Invalid credentials for ingress"
      else
        Result.new "4.0.0", "HTTP #{response.code}"
      end
    rescue IOError, SocketError, SystemCallError => error
      Result.new "4.4.2", "Network error relaying to ingress: #{error.message}"
    rescue Timeout::Error
      Result.new "4.4.2", "Timed out relaying to ingress"
    rescue => error
      Result.new "4.0.0", "Error relaying to ingress: #{error.message}"
    end

    private
      def post(source)
        request = Net::HTTP::Post.new(uri)
        request["Content-Type"]  = CONTENT_TYPE
        request["User-Agent"]    = USER_AGENT
        request["Authorization"] = @authorization
        if source.respond_to?(:to_io)
          request.body_stream    = source.to_io
          request.content_length = source.bytesize
        else
          request.body = source
        end

        with_connection { |http| http.request(request) }
      end

      # Checks out an idle keep-alive connection (or opens a new one) and returns it
      # to the pool only if the request completed; a failed connection is discarded.
      def with_connection
        http = begin
          @idle.pop(true)
        rescue ThreadError
          new_connection
        end
        http.start unless http.started?
        response = yield http
        @idle << http
        response
      rescue
        http&.finish rescue nil
        raise
      end

      def new_connection
        Net::HTTP.new(uri.host, uri.port).tap do |connection|
          if uri.scheme == "https"
            require "openssl"

            connection.use_ssl     = true
            connection.verify_mode = OpenSSL::SSL::VERIFY_PEER
          end

          connection.open_timeout       = 1
          connection.read_timeout       = 10
          connection.keep_alive_timeout = 2
        end
      end
  end
end
