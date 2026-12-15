//! Where a server is, as an address names it.

use crate::error::{Error, Result};
use std::fmt;
use std::path::PathBuf;

/// The path a server upgrades an HTTP connection to its protocol on.
const TUBER_PATH: &str = "/tuber";

/// A server's address, as [`TuberClient::connect`](crate::TuberClient::connect)
/// takes it.
///
/// It prints in full, so a message about `https://q.example.com` says
/// `https://q.example.com:443` and leaves no doubt which port was tried.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Addr {
    /// `host:port`: the queue's own port.
    Tcp(String),
    /// `unix:<path>`: a Unix socket, as tuber's and beanstalkd's `-l` takes it.
    Unix(PathBuf),
    /// `http://` or `https://`: tuber's `--http-port`, or a proxy in front of
    /// it.
    Http(HttpAddr),
}

/// An `http://` or `https://` address: `http://host[:port][/path]`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HttpAddr {
    /// Whether it's `https://`.
    pub tls: bool,
    /// The host, an IPv6 one in its brackets.
    pub host: String,
    /// The port: 80 for `http://` and 443 for `https://` unless given.
    pub port: u16,
    /// Where to ask for the upgrade: `/tuber` unless given. It's the whole
    /// path, so tuber behind a proxy's `/client1` is at `/client1/tuber`.
    pub path: String,
}

impl Addr {
    /// Read an address. One that isn't `unix:` or a URL is taken as
    /// `host:port`, and whether it's a good one is left to connecting.
    pub fn parse(addr: &str) -> Result<Self> {
        if let Some(path) = addr.strip_prefix("unix:") {
            return match path.is_empty() {
                true => Err(bad(addr, "a unix: address needs a path, as in unix:/run/tuber.sock")),
                false => Ok(Self::Unix(path.into())),
            };
        }
        let Some((scheme, rest)) = addr.split_once("://") else {
            return Ok(Self::Tcp(addr.to_string()));
        };
        let tls = match scheme {
            "http" => false,
            "https" => true,
            _ => return Err(bad(addr, "expected host:port, unix:<path>, http:// or https://")),
        };
        HttpAddr::parse(tls, rest).map(Self::Http).map_err(|why| bad(addr, why))
    }
}

impl HttpAddr {
    fn parse(tls: bool, rest: &str) -> Result<Self, &'static str> {
        const FORM: &str = "expected http://host[:port][/path]";
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        // Both go into the request as they are, where a space or a newline
        // would end them early.
        if !rest.bytes().all(|b| b.is_ascii_graphic()) || authority.contains(['?', '#']) || path.contains('#') {
            return Err(FORM);
        }
        if authority.contains('@') {
            return Err("a user or password in the address isn't sent, so leave it out");
        }
        // A port follows the last colon, unless that's inside an IPv6
        // address's brackets.
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !port.contains(']') => {
                let port = port.parse().ok().filter(|&p| p != 0);
                (host, port.ok_or("its port isn't one")?)
            }
            _ => (authority, default_port(tls)),
        };
        if host.is_empty() || (host.contains(':') && !host.starts_with('[')) {
            return Err(FORM);
        }
        let path = match path {
            "" | "/" => TUBER_PATH,
            path => path,
        };
        Ok(Self { tls, host: host.to_string(), port, path: path.to_string() })
    }

    /// What to connect to.
    pub(crate) fn host_port(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// The `Host` header. It leaves out the scheme's own port, as browsers
    /// and curl do, since a proxy may compare it with a bare host.
    pub(crate) fn host_header(&self) -> String {
        match self.port == default_port(self.tls) {
            true => self.host.clone(),
            false => self.host_port(),
        }
    }

    /// The address in full, its path included.
    pub(crate) fn url(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{}:{}{}", self.host, self.port, self.path)
    }
}

fn default_port(tls: bool) -> u16 {
    if tls { 443 } else { 80 }
}

/// The error for an address that can't be used. It leaves out a password.
fn bad(addr: &str, why: &str) -> Error {
    let shown = match (addr.split_once("://"), addr.rsplit_once('@')) {
        (Some((scheme, _)), Some((_, host))) => format!("{scheme}://...@{host}"),
        _ => addr.to_string(),
    };
    Error::InvalidInput(format!("{shown:?}: {why}"))
}

/// The port is always given, and the path if it isn't `/tuber`.
impl fmt::Display for Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp(addr) => f.write_str(addr),
            Self::Unix(path) => write!(f, "unix:{}", path.display()),
            Self::Http(http) => {
                let url = http.url();
                f.write_str(match http.path == TUBER_PATH {
                    true => url.strip_suffix(TUBER_PATH).unwrap_or(&url),
                    false => &url,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(addr: &str) -> HttpAddr {
        match Addr::parse(addr) {
            Ok(Addr::Http(http)) => http,
            other => panic!("{addr}: {other:?}"),
        }
    }

    #[test]
    fn an_http_address_has_a_port_and_a_path_whether_given_or_not() {
        for (addr, host_port, host_header, url) in [
            ("http://q.example.com", "q.example.com:80", "q.example.com", "http://q.example.com:80/tuber"),
            ("http://q.example.com/", "q.example.com:80", "q.example.com", "http://q.example.com:80/tuber"),
            ("http://q:8080", "q:8080", "q:8080", "http://q:8080/tuber"),
            ("https://q.example.com", "q.example.com:443", "q.example.com", "https://q.example.com:443/tuber"),
            ("https://q:443", "q:443", "q", "https://q:443/tuber"),
            ("https://q:80", "q:80", "q:80", "https://q:80/tuber"),
            ("https://q/client1/tuber", "q:443", "q", "https://q:443/client1/tuber"),
            ("http://[::1]", "[::1]:80", "[::1]", "http://[::1]:80/tuber"),
            ("http://[::1]:8080/a", "[::1]:8080", "[::1]:8080", "http://[::1]:8080/a"),
        ] {
            let http = http(addr);
            assert_eq!(http.host_port(), host_port, "{addr}");
            assert_eq!(http.host_header(), host_header, "{addr}");
            assert_eq!(http.url(), url, "{addr}");
        }
    }

    #[test]
    fn an_address_prints_its_port() {
        for (addr, printed) in [
            ("http://q", "http://q:80"),
            ("https://q/", "https://q:443"),
            ("https://q/client1/tuber", "https://q:443/client1/tuber"),
            ("unix:/run/tuber.sock", "unix:/run/tuber.sock"),
            ("q:11300", "q:11300"),
        ] {
            let addr = Addr::parse(addr).unwrap();
            assert_eq!(addr.to_string(), printed);
            assert_eq!(Addr::parse(printed).unwrap(), addr, "it reads back as the same address");
        }
    }

    #[test]
    fn an_address_that_cannot_work_is_refused() {
        for addr in [
            "unix:",
            "http://",
            "http:///tuber",
            "http://:8080",
            "http://q:",
            "http://q:0",
            "http://q:65536",
            "http://q:http",
            "http://::1",
            "http://user:secret@q",
            "http://q?tube=a",
            "http://q/a b",
            "http://q/a\r\nX-Evil: 1",
            "https://q\u{e9}",
            "beanstalk://q:11300",
            "HTTP://q",
        ] {
            let refused = Addr::parse(addr);
            assert!(matches!(refused, Err(Error::InvalidInput(_))), "{addr:?}: {refused:?}");
            assert!(!format!("{refused:?}").contains("secret"), "{refused:?}");
        }
    }
}
