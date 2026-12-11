# Fake Action Mailbox ingress for the integration test. Keeps connections alive like Puma
# and records length and SHA-256 of every POSTed body; GET /results returns them as JSON.
#   POST /status/NNN  answers NNN
#   POST /flip        answers 500, then 200, then 500, ...
#   wrong password    answers 401
require "socket"
require "digest"
require "json"

EXPECTED_AUTH = "Basic " + ["actionmailbox:actionmailbox"].pack("m0")
results = []
flips = 0
mutex = Mutex.new
server = TCPServer.new("0.0.0.0", 8080)
$stdout.sync = true
puts "ingress up"

loop do
  Thread.new(server.accept) do |client|
    while (request_line = client.gets)
      method, path, = request_line.split(" ", 3)
      headers = {}
      while (line = client.gets) && line != "\r\n"
        name, value = line.split(":", 2)
        headers[name.downcase] = value.strip
      end

      if method == "GET"
        code = 200
        body = mutex.synchronize { JSON.generate(results) }
      else
        digest = Digest::SHA256.new
        left = headers["content-length"].to_i
        while left.positive?
          chunk = client.read([left, 1 << 20].min)
          digest << chunk
          left -= chunk.bytesize
        end
        mutex.synchronize do
          results << { "len" => headers["content-length"].to_i, "sha" => digest.hexdigest, "path" => path,
                       "ct" => headers["content-type"], "ua" => headers["user-agent"] }
        end
        code = if headers["authorization"] != EXPECTED_AUTH then 401
               elsif path.include?("/flip") then mutex.synchronize { (flips += 1).odd? ? 500 : 200 }
               else Integer(path[%r{/status/(\d+)}, 1] || 200)
               end
        body = "OK"
      end
      client.write("HTTP/1.1 #{code} X\r\nContent-Length: #{body.bytesize}\r\n\r\n#{body}")
    end
  rescue IOError, SystemCallError
    # client went away
  ensure
    client.close
  end
end
