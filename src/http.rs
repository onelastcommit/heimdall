use anyhow::{Context, Result};
use std::io::{Read, Write};

pub fn request<S: Read + Write>(
    mut stream: S,
    method: &str,
    host: &str,
    path: &str,
    body: Option<&str>,
) -> Result<(u16, String)> {
    let body = body.unwrap_or("");
    let head = format!(
        "{method} {path} HTTP/1.0\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .lines()
        .next()
        .filter(|l| l.starts_with("HTTP/"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .context("the response had no status line")?;
    Ok((status, body.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct Duplex {
        input: Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for Duplex {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.input.read(buf)
        }
    }

    impl Write for Duplex {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.output.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn sends_a_request_and_reads_status_and_body() {
        let mut d = Duplex {
            input: Cursor::new(
                b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"a\":1}".to_vec(),
            ),
            output: Vec::new(),
        };
        let (status, body) =
            request(&mut d, "PATCH", "localhost", "/config/x", Some("{}")).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, "{\"a\":1}");
        let sent = String::from_utf8(d.output).unwrap();
        assert!(sent.starts_with("PATCH /config/x HTTP/1.0\r\n"), "{sent}");
        assert!(sent.contains("Host: localhost\r\n"));
        assert!(sent.contains("Content-Length: 2\r\n"));
        assert!(sent.ends_with("\r\n\r\n{}"));
    }

    #[test]
    fn fails_on_a_malformed_status_line() {
        let mut d = Duplex {
            input: Cursor::new(b"garbage".to_vec()),
            output: Vec::new(),
        };
        assert!(request(&mut d, "GET", "h", "/", None).is_err());
    }
}
