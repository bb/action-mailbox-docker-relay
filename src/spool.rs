//! Collects one message: in memory up to `MEMORY_LIMIT`, beyond that in an anonymous
//! temp file (O_TMPFILE on Linux, so nothing is left behind even on a crash).
//! Lines are joined with CRLF and the final line break is dropped, exactly like
//! midi-smtp-server's `CRLF_ENSURE` mode followed by `chomp!`.

use std::fs::File;
use std::io::{self, Seek, Write};

use bytes::Bytes;
use reqwest::Body;
use tokio_util::io::ReaderStream;

/// In-memory size before spilling to disk; afterwards also the write batch size.
const MEMORY_LIMIT: usize = 1024 * 1024;
const READ_CHUNK: usize = 256 * 1024;

pub struct Spool {
    buf: Vec<u8>,
    file: Option<File>,
    /// bytes already written to `file`
    flushed: u64,
    pending_crlf: bool,
    message_len: u64,
    max_size: u64,
    failed: bool,
}

impl Spool {
    pub fn new(prefix: &[u8], max_size: u64) -> Self {
        let mut buf = Vec::with_capacity(prefix.len().max(16 * 1024));
        buf.extend_from_slice(prefix);
        Spool {
            buf,
            file: None,
            flushed: 0,
            pending_crlf: false,
            message_len: 0,
            max_size,
            failed: false,
        }
    }

    pub fn overflow(&self) -> bool {
        self.message_len > self.max_size
    }

    /// Marks the message as lost (e.g. disk full); the rest of DATA is discarded.
    pub fn poison(&mut self) {
        self.failed = true;
        self.buf = Vec::new();
        self.file = None;
    }

    pub fn poisoned(&self) -> bool {
        self.failed
    }

    pub fn message_len(&self) -> u64 {
        self.message_len
    }

    pub async fn push_line(&mut self, line: &[u8]) -> io::Result<()> {
        let crlf = std::mem::replace(&mut self.pending_crlf, true);
        self.message_len += line.len() as u64 + if crlf { 2 } else { 0 };
        if self.failed || self.overflow() {
            // keep counting, stop storing, and release what was stored so far
            if self.buf.capacity() > 0 || self.file.is_some() {
                self.buf = Vec::new();
                self.file = None;
            }
            return Ok(());
        }
        if crlf {
            self.buf.extend_from_slice(b"\r\n");
        }
        self.buf.extend_from_slice(line);
        if self.buf.len() >= MEMORY_LIMIT {
            self.flush().await?;
        }
        Ok(())
    }

    /// Moves the buffer to the temp file (created on first use) on the blocking pool,
    /// so a slow disk never stalls the async workers.
    async fn flush(&mut self) -> io::Result<()> {
        let file = self.file.take();
        let buf = std::mem::take(&mut self.buf);
        let (file, mut buf) = tokio::task::spawn_blocking(move || -> io::Result<_> {
            let mut file = match file {
                Some(f) => f,
                None => tempfile::tempfile()?,
            };
            file.write_all(&buf)?;
            Ok((file, buf))
        })
        .await
        .map_err(io::Error::other)??;
        self.flushed += buf.len() as u64;
        buf.clear();
        self.buf = buf;
        self.file = Some(file);
        Ok(())
    }

    /// Returns the HTTP body and its exact length.
    pub async fn into_body(mut self) -> io::Result<(Body, u64)> {
        if self.file.is_none() {
            let len = self.buf.len() as u64;
            return Ok((Body::from(Bytes::from(self.buf)), len));
        }
        if !self.buf.is_empty() {
            self.flush().await?;
        }
        let len = self.flushed;
        let mut file = self.file.take().expect("spilled");
        file.rewind()?;
        let reader = tokio::fs::File::from_std(file);
        Ok((
            Body::wrap_stream(ReaderStream::with_capacity(reader, READ_CHUNK)),
            len,
        ))
    }
}
