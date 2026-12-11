//! SMTP session, a byte-for-byte port of the dialog midi-smtp-server 3.3 speaks with the
//! settings of the Ruby version: no AUTH, no STARTTLS, no PIPELINING, no 8BITMIME/SMTPUTF8,
//! CRLF_ENSURE line handling, 30s command timeout, 1 MiB maximum line length.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout_at};

use crate::log::{DEBUG, ERROR, INFO, WARN, ruby_inspect};
use crate::spool::Spool;
use crate::{Shared, stopped};

const CMD_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LINE: usize = 1024 * 1024;
const READ_CHUNK: usize = 64 * 1024;
const MAX_RECIPIENTS: usize = 1000;
const MAX_ADDRESS_LENGTH: usize = 1024;

const R421: &str = "421 Service too busy or not available, closing transmission channel";
const R500: &str = "500 Syntax error, command unrecognised or error in parameters or arguments";
const R500_PIPELINING: &str = "500 Bad input, PIPELINING is not allowed";
const R452: &str = "452 Requested action not taken: insufficient system storage";
const R501: &str = "501 Syntax error in parameters or arguments";
const R503: &str = "503 Bad sequence of commands";
const R451: &str = "451 Requested action aborted: local error in processing";
const R552: &str = "552 Requested mail action aborted: exceeded storage allocation";
const R221: &str = "221 Service closing transmission channel";
const R250_DATA: &str = "250 Requested mail action okay, completed";
const R354: &str = "354 Enter message, ending with \".\" on a line by itself";

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Helo,
    Rset,
    Mail,
    Rcpt,
    Data,
    Quit,
}

struct Session {
    shared: Arc<Shared>,
    local: SocketAddr,
    state: State,
    from: Vec<u8>,
    to: Vec<Vec<u8>>,
    spool: Option<Spool>,
    /// whether the previous line ended with CRLF (see `handle_data_line`)
    prev_crlf: bool,
}

/// Input buffer that hands out complete lines.
struct LineReader {
    buf: Vec<u8>,
    start: usize,
}

impl LineReader {
    /// Next complete line (including its LF) as a range into `buf`.
    fn take_line(&mut self) -> Option<(usize, usize)> {
        let lf = memchr::memchr(b'\n', &self.buf[self.start..])?;
        let range = (self.start, self.start + lf + 1);
        self.start = range.1;
        Some(range)
    }

    fn has_line(&self) -> bool {
        memchr::memchr(b'\n', &self.buf[self.start..]).is_some()
    }

    fn partial_len(&self) -> usize {
        self.buf.len() - self.start
    }

    async fn fill(&mut self, stream: &mut TcpStream) -> std::io::Result<usize> {
        if self.start > 0 {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        self.buf.reserve(READ_CHUNK);
        stream.read_buf(&mut self.buf).await
    }
}

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

fn strip(s: &[u8]) -> &[u8] {
    let ws = |b: &u8| is_ws(*b) || *b == 0;
    let start = s.iter().position(|b| !ws(b)).unwrap_or(s.len());
    let end = s.iter().rposition(|b| !ws(b)).map_or(start, |p| p + 1);
    &s[start..end]
}

fn starts_with_ci(s: &[u8], prefix: &[u8]) -> bool {
    s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// `/^WORD\s*$/i`
fn is_bare(s: &[u8], word: &[u8]) -> bool {
    starts_with_ci(s, word) && s[word.len()..].iter().all(|b| is_ws(*b))
}

/// `/\sWORD/i`, optionally followed by `(\s|$)`
fn has_param(s: &[u8], word: &[u8], bounded: bool) -> bool {
    (1..s.len()).any(|i| {
        is_ws(s[i - 1])
            && starts_with_ci(&s[i..], word)
            && (!bounded || s.get(i + word.len()).is_none_or(|b| is_ws(*b)))
    })
}

fn lossy(s: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(s)
}

/// CRLF_ENSURE: every CR and LF is removed from the line. Borrows if the line only
/// ends with them, which is the normal case.
fn clean_line(raw: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let mut end = raw.len();
    while end > 0 && matches!(raw[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    let body = &raw[..end];
    if memchr::memchr2(b'\r', b'\n', body).is_none() {
        std::borrow::Cow::Borrowed(body)
    } else {
        std::borrow::Cow::Owned(
            body.iter()
                .copied()
                .filter(|b| *b != b'\r' && *b != b'\n')
                .collect(),
        )
    }
}

async fn send(stream: &mut TcpStream, reply: &str) -> std::io::Result<()> {
    log!(DEBUG, ">>> {reply}");
    let mut out = Vec::with_capacity(reply.len() + 2);
    out.extend_from_slice(reply.as_bytes());
    out.extend_from_slice(b"\r\n");
    stream.write_all(&out).await
}

pub async fn serve(
    shared: Arc<Shared>,
    mut stream: TcpStream,
    peer: SocketAddr,
    local: SocketAddr,
) {
    let _guard = ConnectionGuard::new(&shared);
    let (peer, local) = (canonical(peer), canonical(local));
    log!(
        DEBUG,
        "Client connect from {}:{} to {}:{}",
        peer.ip(),
        peer.port(),
        local.ip(),
        local.port()
    );

    let connections = shared.connections.load(Ordering::Relaxed);
    if connections > shared.config.max_connections {
        log!(
            ERROR,
            "Abort connection while too busy, exceeding max_connections! ({R421})"
        );
        let _ = stream.write_all(format!("{R421}\r\n").as_bytes()).await;
    } else if let Ok(_permit) = shared.processings.acquire().await {
        let mut session = Session {
            shared: shared.clone(),
            local,
            state: State::Helo,
            from: Vec::new(),
            to: Vec::new(),
            spool: None,
            prev_crlf: true,
        };
        if let Err(e) = session.run(&mut stream).await {
            log!(DEBUG, "Connection lost: {e}");
        }
    }
    let _ = stream.shutdown().await;
    log!(
        DEBUG,
        "Client disconnect from {}:{} on {}:{}",
        peer.ip(),
        peer.port(),
        local.ip(),
        local.port()
    );
}

fn canonical(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

struct ConnectionGuard<'a>(&'a Shared);

impl<'a> ConnectionGuard<'a> {
    fn new(shared: &'a Shared) -> Self {
        shared.connections.fetch_add(1, Ordering::Relaxed);
        ConnectionGuard(shared)
    }
}

impl Drop for ConnectionGuard<'_> {
    fn drop(&mut self) {
        if self.0.connections.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

impl Session {
    async fn run(&mut self, stream: &mut TcpStream) -> std::io::Result<()> {
        send(
            stream,
            &format!("220 {} says welcome!", self.shared.hostname),
        )
        .await?;
        let mut reader = LineReader {
            buf: Vec::with_capacity(READ_CHUNK),
            start: 0,
        };
        let mut shutdown = self.shared.shutdown.subscribe();
        let mut deadline = Instant::now() + CMD_TIMEOUT;

        loop {
            while let Some((a, b)) = reader.take_line() {
                let pipelined = reader.has_line();
                self.handle_line(stream, &reader.buf[a..b], pipelined)
                    .await?;
                deadline = Instant::now() + CMD_TIMEOUT;
            }
            if self.state == State::Quit {
                return send_quiet(stream, R221).await;
            }
            if reader.partial_len() > MAX_LINE {
                log!(
                    ERROR,
                    "Line exceeds the maximum of {MAX_LINE} bytes, closing connection"
                );
                return send_quiet(stream, R421).await;
            }
            tokio::select! {
                read = timeout_at(deadline, reader.fill(stream)) => match read {
                    Err(_) => {
                        log!(ERROR, "Connection timed out after {}s without input", CMD_TIMEOUT.as_secs());
                        return send_quiet(stream, R421).await;
                    }
                    Ok(Ok(0)) => {
                        log!(DEBUG, "Connection lost due abort by client! (EOF)");
                        return Ok(());
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => return Err(e),
                },
                _ = stopped(&mut shutdown) => {
                    return send_quiet(stream, R221).await;
                }
            }
        }
    }

    async fn handle_line(
        &mut self,
        stream: &mut TcpStream,
        raw: &[u8],
        pipelined: bool,
    ) -> std::io::Result<()> {
        let crlf = raw.ends_with(b"\r\n");
        if self.state == State::Data {
            let prev_crlf = std::mem::replace(&mut self.prev_crlf, crlf);
            return self.handle_data_line(stream, raw, prev_crlf).await;
        }
        if !pipelined {
            self.prev_crlf = crlf;
        }
        let line = clean_line(raw);
        log!(DEBUG, "<<< {}", lossy(&line));
        let reply = if pipelined {
            Err(R500_PIPELINING)
        } else {
            self.command(&line)
        };
        match reply {
            Ok(Some(text)) => send(stream, &text).await?,
            Ok(None) => {}
            Err(error) => {
                log!(ERROR, "{error}");
                send(stream, error).await?;
            }
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.state = State::Rset;
        self.from.clear();
        self.to.clear();
        self.spool = None;
    }

    fn command(&mut self, line: &[u8]) -> Result<Option<String>, &'static str> {
        let host = &self.shared.hostname;
        if starts_with_ci(line, b"HELO") || starts_with_ci(line, b"EHLO") {
            if line.len() > 4 && !is_ws(line[4]) {
                return Err(R500);
            }
            if self.state != State::Helo {
                return Err(R503);
            }
            self.state = State::Rset;
            return Ok(Some(if starts_with_ci(line, b"EHLO") {
                format!("250-{host} at your service!\r\n250 OK")
            } else {
                format!("250 OK {host} at your service!")
            }));
        }
        if is_bare(line, b"NOOP") {
            return Ok(Some("250 OK".into()));
        }
        if is_bare(line, b"RSET") {
            if self.state == State::Helo {
                return Err(R503);
            }
            self.reset();
            return Ok(Some("250 OK".into()));
        }
        if is_bare(line, b"QUIT") {
            self.state = State::Quit;
            return Ok(None);
        }
        if starts_with_ci(line, b"MAIL FROM:") {
            if self.state != State::Rset {
                return Err(R503);
            }
            let data = strip(&line[10..]);
            if has_param(data, b"BODY=", false)
                || has_param(data, b"SMTPUTF8", true)
                || data.len() > MAX_ADDRESS_LENGTH
            {
                return Err(R501);
            }
            self.from = data.to_vec();
            self.state = State::Mail;
            return Ok(Some("250 OK".into()));
        }
        if starts_with_ci(line, b"RCPT TO:") {
            if !matches!(self.state, State::Mail | State::Rcpt) {
                return Err(R503);
            }
            let data = strip(&line[8..]);
            if data.len() > MAX_ADDRESS_LENGTH {
                return Err(R501);
            }
            if self.to.len() >= MAX_RECIPIENTS {
                return Err(R452);
            }
            self.to.push(data.to_vec());
            self.state = State::Rcpt;
            return Ok(Some("250 OK".into()));
        }
        if is_bare(line, b"DATA") {
            if self.state != State::Rcpt {
                return Err(R503);
            }
            self.state = State::Data;
            let prefix: Vec<u8> = self
                .to
                .iter()
                .flat_map(|to| [b"X-Original-To: ".as_slice(), to, b"\n"].concat())
                .collect();
            self.spool = Some(Spool::new(&prefix, self.shared.config.max_message_size));
            return Ok(Some(R354.into()));
        }
        // STARTTLS, AUTH (both disabled) and anything unknown
        Err(R500)
    }

    async fn handle_data_line(
        &mut self,
        stream: &mut TcpStream,
        raw: &[u8],
        prev_crlf: bool,
    ) -> std::io::Result<()> {
        // DATA ends only on exactly "." CRLF after a CRLF-terminated line. Every other
        // lone "." (".\n", "\n.\r\n", ".\r\r\n") is message content, so a message cannot
        // smuggle a second SMTP transaction past a stricter upstream MTA.
        let terminator = raw == b".\r\n" && prev_crlf;
        if !terminator {
            let line = clean_line(raw);
            // dot-unstuffing (RFC 5321 4.5.2), except for a lone non-terminating "."
            let content = match line.as_ref() {
                b"." => &line[..],
                other => other.strip_prefix(b".").unwrap_or(other),
            };
            let spool = self.spool.as_mut().expect("spool exists in DATA state");
            if let Err(e) = spool.push_line(content).await {
                // like any exception in midi-smtp-server: 451 once the message is complete
                log!(ERROR, "Unable to spool message: {e}");
                spool.poison();
            }
            return Ok(());
        }

        let spool = self.spool.take().expect("spool exists in DATA state");
        let recipients = ruby_inspect(&self.to);
        let from = lossy(&self.from).into_owned();
        log!(
            DEBUG,
            "mail received at: [{}:{}] from: {from} for recipient(s): {recipients}...",
            self.local.ip(),
            self.local.port()
        );

        let reply = if spool.poisoned() {
            R451
        } else if spool.overflow() {
            log!(
                WARN,
                "Mail from: {from} for recipient(s): {recipients} rejected: {} bytes exceed MAX_MESSAGE_SIZE of {} bytes",
                spool.message_len(),
                self.shared.config.max_message_size
            );
            R552
        } else {
            match spool.into_body().await {
                Ok((body, len)) => {
                    let result = self.shared.relayer.relay(body, len).await;
                    log!(INFO, "Mail from: {from} for recipient(s): {recipients}");
                    match result {
                        Ok(message) => {
                            log!(DEBUG, "SUCCESS: {message}");
                            R250_DATA
                        }
                        Err(message) => {
                            log!(WARN, "TRANSIENT FAILURE: {message}");
                            // Only accept the mail once the ingress has it: a 451 makes the
                            // sending server keep the mail and retry later.
                            R451
                        }
                    }
                }
                Err(e) => {
                    log!(ERROR, "Unable to read spooled message: {e}");
                    R451
                }
            }
        };
        if reply != R250_DATA {
            log!(ERROR, "{reply}");
        }
        self.reset();
        send(stream, reply).await
    }
}

/// Final reply before closing; the peer may already be gone.
async fn send_quiet(stream: &mut TcpStream, reply: &str) -> std::io::Result<()> {
    let _ = stream.write_all(format!("{reply}\r\n").as_bytes()).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_follow_ruby_regexes() {
        assert!(is_bare(b"quit  ", b"QUIT"));
        assert!(!is_bare(b"QUITX", b"QUIT"));
        assert!(has_param(b"<a@b> BODY=8BITMIME", b"BODY=", false));
        assert!(!has_param(b"BODY=8BITMIME", b"BODY=", false));
        assert!(has_param(b"<a@b> smtputf8", b"SMTPUTF8", true));
        assert!(!has_param(b"<a@b> SMTPUTF8X", b"SMTPUTF8", true));
        assert_eq!(strip(b"  <a@x>  "), b"<a@x>");
        assert_eq!(strip(b"   "), b"");
        assert_eq!(clean_line(b"abc\r\n").as_ref(), b"abc");
        assert_eq!(clean_line(b"a\rb\n").as_ref(), b"ab");
        assert_eq!(clean_line(b"\n").as_ref(), b"");
    }
}
