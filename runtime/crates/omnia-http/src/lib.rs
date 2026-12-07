//! Minimal HTTP/1.1 client and SSE reader for loopback traffic.
//!
//! Scope is deliberately tiny: POST a JSON body to `127.0.0.1` or a unix
//! socket, read a response or stream Server-Sent Events back. That is the
//! entire surface the model layer needs. [`server`] is the other half, as
//! small: reading one request and writing one response, for the model
//! scheduler that sits in front of llama.cpp.
//!
//! It is not a general HTTP client and must not become one. No TLS, no
//! redirects, no connection pool, no proxies. If something ever needs to talk
//! to a remote host over TLS -- cloud escalation, the builder's package archive
//! -- that belongs behind a feature flag with a real client, not here.

#![forbid(unsafe_op_in_unsafe_fn)]

pub mod server;
mod sse;

pub use sse::{SseEvent, SseReader};

use std::fmt;
use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug)]
pub enum HttpError {
    Connect {
        addr: String,
        source: std::io::Error,
    },
    Io(std::io::Error),
    /// The response did not parse as HTTP/1.1.
    Malformed(String),
    /// A 4xx or 5xx, with whatever body came back for diagnosis.
    Status {
        code: u16,
        body: String,
    },
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HttpError::Connect { addr, source } => {
                write!(f, "cannot connect to {addr}: {source}")
            }
            HttpError::Io(e) => write!(f, "{e}"),
            HttpError::Malformed(what) => write!(f, "malformed HTTP response: {what}"),
            HttpError::Status { code, body } => {
                let trimmed = body.trim();
                if trimmed.is_empty() {
                    write!(f, "HTTP {code}")
                } else {
                    // Cap it: an HTML error page in a log line helps nobody.
                    let short: String = trimmed.chars().take(300).collect();
                    write!(f, "HTTP {code}: {short}")
                }
            }
        }
    }
}

impl std::error::Error for HttpError {}

impl From<std::io::Error> for HttpError {
    fn from(e: std::io::Error) -> Self {
        HttpError::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, HttpError>;

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone)]
enum Target {
    Tcp {
        host: String,
        port: u16,
    },
    /// A unix socket. Who is connecting is then known to the server, from
    /// the kernel, which is what the model scheduler keys on.
    Unix(PathBuf),
}

#[derive(Debug, Clone)]
pub struct Client {
    target: Target,
    timeout: Duration,
}

impl Client {
    pub fn new(host: impl Into<String>, port: u16, timeout: Duration) -> Client {
        Client {
            target: Target::Tcp {
                host: host.into(),
                port,
            },
            timeout,
        }
    }

    pub fn unix(path: impl Into<PathBuf>, timeout: Duration) -> Client {
        Client {
            target: Target::Unix(path.into()),
            timeout,
        }
    }

    fn addr(&self) -> String {
        match &self.target {
            Target::Tcp { host, port } => format!("{host}:{port}"),
            Target::Unix(path) => path.display().to_string(),
        }
    }

    fn host_header(&self) -> &str {
        match &self.target {
            Target::Tcp { host, .. } => host,
            Target::Unix(_) => "localhost",
        }
    }

    fn connect(&self) -> Result<Stream> {
        let addr = self.addr();
        let failed = |source| HttpError::Connect {
            addr: addr.clone(),
            source,
        };
        let stream = match &self.target {
            Target::Tcp { .. } => {
                let stream = TcpStream::connect(&addr).map_err(failed)?;
                // Small JSON bodies: Nagle would add latency for no benefit.
                let _ = stream.set_nodelay(true);
                Stream::Tcp(stream)
            }
            Target::Unix(path) => Stream::Unix(UnixStream::connect(path).map_err(failed)?),
        };
        stream.set_timeouts(self.timeout)?;
        Ok(stream)
    }

    fn request_bytes(&self, method: &str, path: &str, body: &str, stream_sse: bool) -> Vec<u8> {
        let accept = if stream_sse {
            "text/event-stream"
        } else {
            "application/json"
        };
        // Connection: close means the server signals the end of a body with
        // neither Content-Length nor chunked encoding by closing. A stream
        // ends the same way, and nothing here reuses a connection.
        let connection = "close";
        format!(
            "{method} {path} HTTP/1.1\r\n\
             Host: {host}\r\n\
             Accept: {accept}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {len}\r\n\
             Connection: {connection}\r\n\
             \r\n\
             {body}",
            host = self.host_header(),
            len = body.len(),
        )
        .into_bytes()
    }

    /// POST a JSON body, read the whole response.
    pub fn post_json(&self, path: &str, body: &str) -> Result<Response> {
        let mut stream = self.connect()?;
        stream.write_all(&self.request_bytes("POST", path, body, false))?;
        stream.flush()?;

        let mut reader = BufReader::new(stream);
        let (status, headers) = read_head(&mut reader)?;
        let body = read_body(&mut reader, &headers)?;
        let response = Response {
            status,
            headers,
            body,
        };

        if !(200..300).contains(&response.status) {
            return Err(HttpError::Status {
                code: response.status,
                body: response.body,
            });
        }
        Ok(response)
    }

    /// Any method, and the response whatever its status: for relaying one
    /// server's answer through another.
    pub fn request(&self, method: &str, path: &str, body: &str) -> Result<Response> {
        let mut stream = self.connect()?;
        stream.write_all(&self.request_bytes(method, path, body, false))?;
        stream.flush()?;
        let mut reader = BufReader::new(stream);
        let (status, headers) = read_head(&mut reader)?;
        let body = read_body(&mut reader, &headers)?;
        Ok(Response {
            status,
            headers,
            body,
        })
    }

    pub fn get(&self, path: &str) -> Result<Response> {
        let mut stream = self.connect()?;
        stream.write_all(&self.request_bytes("GET", path, "", false))?;
        stream.flush()?;

        let mut reader = BufReader::new(stream);
        let (status, headers) = read_head(&mut reader)?;
        let body = read_body(&mut reader, &headers)?;
        let response = Response {
            status,
            headers,
            body,
        };

        if !(200..300).contains(&response.status) {
            return Err(HttpError::Status {
                code: response.status,
                body: response.body,
            });
        }
        Ok(response)
    }

    /// POST a JSON body and stream Server-Sent Events back.
    ///
    /// Returns as soon as the headers are in, so the caller sees the first
    /// token without waiting for generation to finish.
    pub fn post_sse(&self, path: &str, body: &str) -> Result<SseReader<BufReader<Body>>> {
        let mut stream = self.connect()?;
        stream.write_all(&self.request_bytes("POST", path, body, true))?;
        stream.flush()?;

        let mut reader = BufReader::new(stream);
        let (status, headers) = read_head(&mut reader)?;
        if !(200..300).contains(&status) {
            // Error bodies are small; read what is there for the message.
            let body = read_body(&mut reader, &headers).unwrap_or_default();
            return Err(HttpError::Status { code: status, body });
        }
        // llama.cpp streams with chunked encoding. Its size lines are framing,
        // not events, and a chunk can end in the middle of an event's line,
        // so they are taken out before the event reader sees a byte.
        let body = if is_chunked(&headers) {
            Body::Chunked(Chunked::new(reader))
        } else {
            Body::Plain(reader)
        };
        Ok(SseReader::new(BufReader::new(body)))
    }

    /// Is anything listening? Used by `omni doctor` and by the shell
    /// integration, which must fall through silently when the answer is no.
    pub fn reachable(&self) -> bool {
        match &self.target {
            Target::Tcp { .. } => TcpStream::connect(self.addr()).is_ok(),
            Target::Unix(path) => UnixStream::connect(path).is_ok(),
        }
    }
}

/// A connection, over TCP or a unix socket.
#[derive(Debug)]
pub enum Stream {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl Stream {
    pub fn try_clone(&self) -> std::io::Result<Stream> {
        Ok(match self {
            Stream::Tcp(s) => Stream::Tcp(s.try_clone()?),
            Stream::Unix(s) => Stream::Unix(s.try_clone()?),
        })
    }

    pub fn set_timeouts(&self, timeout: Duration) -> std::io::Result<()> {
        match self {
            Stream::Tcp(s) => {
                s.set_read_timeout(Some(timeout))?;
                s.set_write_timeout(Some(timeout))
            }
            Stream::Unix(s) => {
                s.set_read_timeout(Some(timeout))?;
                s.set_write_timeout(Some(timeout))
            }
        }
    }
}

impl std::os::fd::AsRawFd for Stream {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        match self {
            Stream::Tcp(s) => s.as_raw_fd(),
            Stream::Unix(s) => s.as_raw_fd(),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.read(buf),
            Stream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.write(buf),
            Stream::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Tcp(s) => s.flush(),
            Stream::Unix(s) => s.flush(),
        }
    }
}

/// Read the status line and headers. Leaves the reader positioned at the body.
pub fn read_head<R: Read>(reader: &mut BufReader<R>) -> Result<(u16, Vec<(String, String)>)> {
    let status_line = read_line(reader)?;
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") {
        return Err(HttpError::Malformed(format!(
            "bad status line: {status_line:?}"
        )));
    }
    let status: u16 = parts
        .next()
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| HttpError::Malformed(format!("bad status code in {status_line:?}")))?;

    let mut headers = Vec::new();
    loop {
        let line = read_line(reader)?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
        // A header line with no colon is malformed; skipping it is kinder than
        // failing the whole response over a stray line.
    }
    Ok((status, headers))
}

/// Read one CRLF-terminated line, without the terminator.
pub(crate) fn read_line<R: Read>(reader: &mut BufReader<R>) -> Result<String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let read = reader.read(&mut byte)?;
        if read == 0 {
            if line.is_empty() {
                return Err(HttpError::Malformed("connection closed mid-header".into()));
            }
            break;
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line).map_err(|e| HttpError::Malformed(format!("non-UTF-8 header: {e}")))
}

pub fn is_chunked(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked"))
}

/// A streamed response body, with any transfer encoding already removed.
#[derive(Debug)]
pub enum Body {
    Plain(BufReader<Stream>),
    Chunked(Chunked<BufReader<Stream>>),
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Body::Plain(reader) => reader.read(buf),
            Body::Chunked(reader) => reader.read(buf),
        }
    }
}

/// Decodes `Transfer-Encoding: chunked` as the bytes arrive, so a stream
/// can be read before it has ended.
#[derive(Debug)]
pub struct Chunked<R> {
    inner: R,
    /// Bytes left in the current chunk.
    remaining: usize,
    done: bool,
}

impl<R: Read> Chunked<BufReader<R>> {
    fn new(inner: BufReader<R>) -> Self {
        Chunked {
            inner,
            remaining: 0,
            done: false,
        }
    }
}

impl<R: Read> Read for Chunked<BufReader<R>> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let invalid = |what: String| std::io::Error::new(std::io::ErrorKind::InvalidData, what);
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let size_line = read_line(&mut self.inner).map_err(|e| invalid(e.to_string()))?;
            let hex = size_line.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(hex, 16)
                .map_err(|_| invalid(format!("bad chunk size: {size_line:?}")))?;
            if size == 0 {
                self.done = true;
                return Ok(0);
            }
            self.remaining = size;
        }
        let wanted = buf.len().min(self.remaining);
        let read = self.inner.read(&mut buf[..wanted])?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed inside a chunk",
            ));
        }
        self.remaining -= read;
        if self.remaining == 0 {
            // Each chunk is followed by CRLF.
            let _ = read_line(&mut self.inner).map_err(|e| invalid(e.to_string()))?;
        }
        Ok(read)
    }
}

pub fn read_body<R: Read>(
    reader: &mut BufReader<R>,
    headers: &[(String, String)],
) -> Result<String> {
    if is_chunked(headers) {
        return read_chunked(reader);
    }

    let length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok());

    let mut body = Vec::new();
    match length {
        Some(n) => {
            body.resize(n, 0);
            reader.read_exact(&mut body)?;
        }
        // No length and no chunking: the body runs to end of stream. Legal
        // under Connection: close, which is what unary requests send.
        None => {
            reader.read_to_end(&mut body)?;
        }
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn read_chunked<R: Read>(reader: &mut BufReader<R>) -> Result<String> {
    let mut body = Vec::new();
    loop {
        let size_line = read_line(reader)?;
        // Chunk extensions come after a ';' and are ignored.
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex, 16)
            .map_err(|_| HttpError::Malformed(format!("bad chunk size: {size_line:?}")))?;
        if size == 0 {
            // Trailers, then the final blank line.
            while !read_line(reader)?.is_empty() {}
            break;
        }
        let mut chunk = vec![0u8; size];
        reader.read_exact(&mut chunk)?;
        body.extend_from_slice(&chunk);
        // Each chunk is followed by CRLF.
        let _ = read_line(reader)?;
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

#[cfg(test)]
mod tests;
