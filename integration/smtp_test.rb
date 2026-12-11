# Talks SMTP to the relays started by run.sh and prints a transcript: every command and reply,
# and for each relayed mail whether the ingress got exactly the expected bytes.
# run.sh compares the transcript with expected.txt.
require "socket"
require "digest"
require "json"
require "net/http"

def results = JSON.parse(Net::HTTP.get(URI("http://ingress:8080/results")))

class Session
  attr_reader :log

  def initialize(host)
    attempts = 0
    begin
      @socket = TCPSocket.new(host, 2525)
    rescue SystemCallError, SocketError
      raise if (attempts += 1) > 50
      sleep 0.2
      retry
    end
    # a broken relay must fail the test, not hang it
    @socket.timeout = 10
    @log = ["S: #{reply}"]
  end

  def reply
    return "(no reply)" if @dead

    text = +""
    while (line = @socket.gets)
      text << line
      break unless line[3] == "-"
    end
    @dead = true if text.empty?
    text.empty? ? "(connection closed)" : text.chomp.gsub("\r\n", "\\r\\n")
  rescue IO::TimeoutError, SystemCallError
    @dead = true
    "(no reply)"
  end

  # one reply per line sent, so pipelined input never desynchronizes the dialog
  def cmd(command)
    raw(command)
    @log << "C: #{command.inspect}"
    command.count("\n").times { @log << "S: #{reply}" }
  end

  def raw(data)
    @socket.write(data) unless @dead
  rescue IO::TimeoutError, SystemCallError
    @dead = true
  end

  def close = @socket.close

  def mail(rcpts, lines)
    cmd "MAIL FROM:<a@x.test>\r\n"
    rcpts.each { cmd "RCPT TO:#{_1}\r\n" }
    cmd "DATA\r\n"
    lines.each_slice(4096) { raw(_1.join) }
    cmd ".\r\n"
  end
end

# The body the ingress must receive: X-Original-To per recipient, then the content
# without the final line break, CRs only as part of CRLF, and dots unstuffed.
# DATA ends only on "." CRLF after a CRLF-terminated line; any other lone "." is content.
def expected_body(rcpts, lines)
  previous_crlf = true
  content = lines.map do |raw|
    raise "test bug: terminator inside content" if raw == ".\r\n" && previous_crlf
    previous_crlf = raw.end_with?("\r\n")
    line = raw.delete("\r\n")
    line == "." ? line : line.delete_prefix(".")
  end
  rcpts.map { "X-Original-To: #{_1}\n" }.join + content.join("\r\n")
end

out = []

# 1. dialog: command order, unknown commands, pipelining, limits
s = Session.new("relay")
["NOOP\r\n", "MAIL FROM:<a@x.test>\r\n", "RSET\r\n", "FOO\r\n", "STARTTLS\r\n", "AUTH PLAIN\r\n", "DATA\r\n",
 "EHLO client.test\r\n", "EHLO again\r\n", "RSET\r\n", "RCPT TO:<b@x.test>\r\n", "MAIL FROM:<a@x.test> BODY=8BITMIME\r\n",
 "MAIL FROM:<a@x.test> SMTPUTF8\r\n", "MAIL FROM:<a@x.test> BODY=FOO\r\n", "mail from:  <a@x.test>  \r\n", "DATA\r\n",
 "rcpt to:<b@x.test>\r\n", "RCPT TO:<c@x.test>\r\n", "NOOP\r\nNOOP\r\n", "RSET\r\n", "HELO x\r\n", "QUIT\r\n"].each { s.cmd(_1) }
out.concat(s.log)
s = Session.new("relay")
s.cmd "helo\r\n"
s.cmd "ehlo\r\n"
s.cmd "HELO x\r\n"
s.cmd "quit\r\n"
out.concat(s.log)
s = Session.new("relay")
s.cmd "EHLO x\r\n"
s.cmd "MAIL FROM:<#{"a" * 1100}@x.test>\r\n"
s.cmd "MAIL FROM:<a@x.test>\r\n"
s.cmd "RCPT TO:<#{"b" * 1100}@x.test>\r\n"
replies = Hash.new(0)
1001.times do |i|
  s.cmd "RCPT TO:<r#{i}@x.test>\r\n"
  replies[s.log.pop] += 1
  s.log.pop
end
s.log << "1001 x RCPT: #{replies.inspect}"
s.cmd "QUIT\r\n"
out.concat(s.log)

# 2. content: several mails in one session, each checked byte for byte at the ingress
cases = {
  "simple" => [["<b@x.test>"], ["Subject: hi\r\n", "\r\n", "hello\r\n"]],
  "multi-rcpt" => [["<b@x.test>", "<c@x.test>", "d@x.test"], ["Subject: multi\r\n", "\r\n", "x\r\n"]],
  "dots+cr+lf" => [["<b@x.test>"], ["Subject: dots\r\n", "\r\n", "..leading dot\r\n", "..\r\n", "bare\rcr inside\r\n",
                                      "lf only\n", "\r\n", "\r\n", "end\r\n"]],
  "empty" => [["<b@x.test>"], []],
  "smuggle-lf" => [["<b@x.test>"], ["Subject: s\r\n", "\r\n", "body\n", ".\n", "MAIL FROM:<evil@x.test>\n", "bare\n", ".\r\n", "after\r\n"]],
  "smuggle-crlf-lf" => [["<b@x.test>"], ["x\r\n", ".\n", "RCPT TO:<evil@x.test>\r\n", ".\r\r\n", "y\r\n"]],
  "200KiB" => [["<b@x.test>"], ["Subject: big\r\n", "\r\n"] + Array.new(2700) { "#{_1.to_s.rjust(6)} #{"y" * 68}\r\n" }],
  "5MiB" => [["<b@x.test>"], ["Subject: bigger\r\n", "\r\n"] + Array.new(70_000) { ".#{_1}#{"z" * 70}\r\n" }],
}
s = Session.new("relay")
s.cmd "EHLO c\r\n"
cases.each_value { |rcpts, lines| s.mail(rcpts, lines) }
s.cmd "QUIT\r\n"
out.concat(s.log.reject { _1.start_with?('C: ".') })
received = results
cases.each_with_index do |(name, (rcpts, lines)), i|
  body = expected_body(rcpts, lines)
  got = received[i] || {}
  ok = got["len"] == body.bytesize && got["sha"] == Digest::SHA256.hexdigest(body)
  out << "BODY #{name}: #{ok ? "OK" : "MISMATCH got=#{got["len"]} want=#{body.bytesize}"} ct=#{got["ct"]} path=#{got["path"]}"
end
out << "UA: #{received.dig(0, "ua")}" << "requests: #{received.size}"

# 3. relay failures answer 451 so the sender retries; one failure does not end the session
def data_replies(host, bodies)
  s = Session.new(host)
  s.cmd "EHLO c\r\n"
  codes = bodies.map do |body|
    s.mail(["<b@x.test>"], [body])
    s.log.last[3, 3]
  end
  s.cmd "QUIT\r\n"
  s.close
  codes.join(" ")
end
out << "ingress 500: #{data_replies("relay-500", ["a\r\n"])}"
out << "wrong password: #{data_replies("relay-badpw", ["a\r\n"])}"
out << "ingress down: #{data_replies("relay-down", ["a\r\n"])}"
out << "laravel-mailbox: #{data_replies("relay-laravel", ["a\r\n"])} ct=#{results.last["ct"]}"
out << "laravel-mailbox with message/rfc822: #{data_replies("relay-laravel-822", ["a\r\n"])}"
out << "500, 200, 500: #{data_replies("relay-flip", ["a\r\n", "b\r\n", "c\r\n"])}"

# 4. MAX_MESSAGE_SIZE=1000 and MAX_CONNECTIONS=1 on relay-small
# 211 KiB arrives in several 64 KiB pieces: the limit must count across all of them
big = "#{"x" * 78}\r\n" * 2700
out << "1000 bytes, 1001 bytes, 1 byte, 211 KiB, 1 byte: " +
       data_replies("relay-small", ["x" * 1000 + "\r\n", "x" * 1001 + "\r\n", "x\r\n", big, "x\r\n"])
# 5. full /tmp: mails over 1 MiB are spooled there; 451 lets the sender retry later.
# With 1200 KiB of /tmp, the first MiB fits and the rest does not, so the disk runs out
# while the spool is written (Ruby) or flushed for sending (Rust).
out << "/tmp full, 1.5 MiB then 1 byte: #{data_replies("relay-full", ["#{"x" * 78}\r\n" * 19_660, "x\r\n"])}"

held = Session.new("relay-small")
second = Session.new("relay-small")
out << "second connection: #{second.log.first}"
second.close
held.close

puts out
