//! The server half, as small as the client: read one request, write one
//! response, close. It exists for the model scheduler in `omnia-modeld`,
//! which stands in front of llama.cpp and has to read what each caller asks
//! before deciding when it runs.
//!
//! Bounded everywhere a caller controls a size: a request line, a header, the
//! number of headers and the body. Every caller is local, but a local caller
//! is still not trusted with the daemon's memory.

use std::io::{BufReader, Read, Write};

use crate::{is_chunked, HttpError, Result};

/// A prompt of a full 8192-token context is around 40 KB of JSON. This is
/// two hundred times that.
pub const MAX_BODY: usize = 8 << 20;
const MAX_LINE: usize = 16 << 10;
const MAX_HEADERS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    /// The path, without any query string.
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn line<R: Read>(reader: &mut BufReader<R>) -> Result<Option<String>> {
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if reader.read(&mut byte)? == 0 {
            return Ok(if bytes.is_empty() {
                None
            } else {
                Some(finish(bytes)?)
            });
        }
        if byte[0] == b'\n' {
            return Ok(Some(finish(bytes)?));
        }
        if bytes.len() >= MAX_LINE {
            return Err(HttpError::Malformed("a line longer than 16 KiB".into()));
        }
        bytes.push(byte[0]);
    }
}

fn finish(mut bytes: Vec<u8>) -> Result<String> {
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    String::from_utf8(bytes).map_err(|e| HttpError::Malformed(format!("non-UTF-8 header: {e}")))
}

/// Read one request. `Ok(None)` when the peer closed without sending one.
pub fn read_request<R: Read>(reader: &mut BufReader<R>) -> Result<Option<Request>> {
    let Some(request_line) = line(reader)? else {
        return Ok(None);
    };
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(HttpError::Malformed(format!(
            "bad request line: {request_line:?}"
        )));
    };
    if !version.starts_with("HTTP/1.") {
        return Err(HttpError::Malformed(format!("not HTTP/1: {version:?}")));
    }
    let path = target.split('?').next().unwrap_or(target).to_string();

    let mut headers = Vec::new();
    loop {
        let Some(header) = line(reader)? else {
            return Err(HttpError::Malformed("connection closed mid-header".into()));
        };
        if header.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(HttpError::Malformed("too many headers".into()));
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }

    let body = if is_chunked(&headers) {
        read_chunked_body(reader)?
    } else {
        let length = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .map(|(_, v)| {
                v.parse::<usize>()
                    .map_err(|_| HttpError::Malformed(format!("bad Content-Length: {v:?}")))
            })
            .transpose()?
            .unwrap_or(0);
        if length > MAX_BODY {
            return Err(HttpError::Malformed(format!(
                "a body of {length} bytes, more than {MAX_BODY}"
            )));
        }
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body)?;
        body
    };

    Ok(Some(Request {
        method: method.to_string(),
        path,
        headers,
        body,
    }))
}

fn read_chunked_body<R: Read>(reader: &mut BufReader<R>) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let size_line =
            line(reader)?.ok_or_else(|| HttpError::Malformed("closed inside a chunk".into()))?;
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex, 16)
            .map_err(|_| HttpError::Malformed(format!("bad chunk size: {size_line:?}")))?;
        if size == 0 {
            while !line(reader)?.unwrap_or_default().is_empty() {}
            return Ok(body);
        }
        if body.len() + size > MAX_BODY {
            return Err(HttpError::Malformed(format!(
                "a body of more than {MAX_BODY} bytes"
            )));
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader.read_exact(&mut body[start..])?;
        let _ = line(reader)?;
    }
}

pub fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

/// A whole response, then the connection closes.
pub fn write_response<W: Write>(
    writer: &mut W,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    write!(
        writer,
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        reason(status),
        body.len()
    )?;
    writer.write_all(body)?;
    writer.flush()
}

/// A JSON error body in llama.cpp's own shape, so a client that already reads
/// the server's errors reads these too.
pub fn error_body(status: u16, message: &str) -> Vec<u8> {
    let kind = match status {
        403 => "permission_error",
        429 => "budget_exhausted",
        501 => "not_supported_error",
        400 | 413 => "invalid_request_error",
        _ => "server_error",
    };
    let message = message.replace('\\', "\\\\").replace('"', "\\\"");
    format!("{{\"error\":{{\"code\":{status},\"message\":\"{message}\",\"type\":\"{kind}\"}}}}")
        .into_bytes()
}

/// A response written as it is produced: chunked, so a stream can end
/// without the length being known when it started.
pub struct ChunkedWriter<W: Write> {
    inner: W,
}

impl<W: Write> ChunkedWriter<W> {
    pub fn start(mut inner: W, status: u16, content_type: &str) -> std::io::Result<Self> {
        write!(
            inner,
            "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\n\
             Transfer-Encoding: chunked\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
            reason(status)
        )?;
        inner.flush()?;
        Ok(ChunkedWriter { inner })
    }

    pub fn chunk(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        write!(self.inner, "{:x}\r\n", bytes.len())?;
        self.inner.write_all(bytes)?;
        self.inner.write_all(b"\r\n")?;
        self.inner.flush()
    }

    pub fn finish(mut self) -> std::io::Result<()> {
        self.inner.write_all(b"0\r\n\r\n")?;
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> Result<Option<Request>> {
        read_request(&mut BufReader::new(raw.as_bytes()))
    }

    #[test]
    fn a_post_is_read_with_its_body() {
        let request =
            parse("POST /completion?x=1 HTTP/1.1\r\nHost: a\r\nContent-Length: 7\r\n\r\n{\"a\":1}")
                .unwrap()
                .unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/completion");
        assert_eq!(request.header("host"), Some("a"));
        assert_eq!(request.body, b"{\"a\":1}");
    }

    #[test]
    fn a_chunked_body_is_joined() {
        let request = parse(
            "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n",
        )
        .unwrap()
        .unwrap();
        assert_eq!(request.body, b"abcde");
    }

    #[test]
    fn sizes_a_caller_controls_are_bounded() {
        let huge = format!(
            "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY + 1
        );
        assert!(parse(&huge).is_err());
        let long_line = format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(MAX_LINE + 1));
        assert!(parse(&long_line).is_err());
        let many: String = (0..=MAX_HEADERS).map(|i| format!("X-{i}: y\r\n")).collect();
        assert!(parse(&format!("GET / HTTP/1.1\r\n{many}\r\n")).is_err());
    }

    #[test]
    fn a_closed_connection_is_no_request() {
        assert_eq!(parse("").unwrap(), None);
    }

    #[test]
    fn a_response_round_trips_through_the_client_reader() {
        let mut out = Vec::new();
        write_response(
            &mut out,
            429,
            "application/json",
            &error_body(429, "a \"b\""),
        )
        .unwrap();
        let mut reader = BufReader::new(out.as_slice());
        let (status, headers) = crate::read_head(&mut reader).unwrap();
        assert_eq!(status, 429);
        let body = crate::read_body(&mut reader, &headers).unwrap();
        assert!(body.contains("\"type\":\"budget_exhausted\""), "{body}");
        assert!(body.contains("a \\\"b\\\""), "{body}");
    }

    #[test]
    fn a_chunked_response_reads_back_as_written() {
        let mut out = Vec::new();
        {
            let mut writer = ChunkedWriter::start(&mut out, 200, "text/event-stream").unwrap();
            writer.chunk(b"data: one\n\n").unwrap();
            writer.chunk(b"data: two\n\n").unwrap();
            writer.finish().unwrap();
        }
        let mut reader = BufReader::new(out.as_slice());
        let (status, headers) = crate::read_head(&mut reader).unwrap();
        assert_eq!(status, 200);
        assert_eq!(
            crate::read_body(&mut reader, &headers).unwrap(),
            "data: one\n\ndata: two\n\n"
        );
    }
}
