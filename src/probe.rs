use crate::http;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

pub trait Probe {
    fn healthy(&self, port: u16, path: &str) -> bool;
}

pub struct TcpProbe;

impl Probe for TcpProbe {
    fn healthy(&self, port: u16, path: &str) -> bool {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let timeout = Duration::from_secs(5);
        let Ok(stream) = TcpStream::connect_timeout(&addr, timeout) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        matches!(
            http::request(stream, "GET", "127.0.0.1", path, None),
            Ok((200..=299, _))
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn serve(status: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ = s.write_all(format!("HTTP/1.0 {status}\r\n\r\nok").as_bytes());
        });
        port
    }

    #[test]
    fn a_2xx_is_healthy() {
        assert!(TcpProbe.healthy(serve("204 No Content"), "/health"));
    }

    #[test]
    fn a_5xx_is_not() {
        assert!(!TcpProbe.healthy(serve("503 Service Unavailable"), "/health"));
    }

    #[test]
    fn nothing_listening_is_not() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert!(!TcpProbe.healthy(port, "/health"));
    }
}
