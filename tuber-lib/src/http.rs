//! Switching an HTTP connection to tuber's protocol (tuber's `docs/auth.md`).
//!
//! The client asks with a `GET /tuber` that has `Upgrade: tuber`, the server
//! answers `101 Switching Protocols`, and from the next byte on the connection
//! carries the ordinary protocol. It exists for what a proxy in front can add:
//! TLS, and later authentication.

use crate::addr::HttpAddr;
use crate::error::{Error, Result};
use std::io;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const PROTOCOL: &str = "tuber";
/// The longest line read in an answer's head, as tuber has it for a request's.
const MAX_LINE: u64 = 8 * 1024;
/// The most headers read in one.
const MAX_HEADERS: usize = 100;

/// Ask the server at the other end of `stream` to switch to tuber's protocol.
///
/// `stream` is the buffered stream the protocol then goes on with: whatever
/// arrived hard behind the answer is in its buffer, and belongs to the
/// protocol.
pub(crate) async fn upgrade<S>(stream: &mut S, addr: &HttpAddr) -> Result<()>
where
    S: AsyncBufRead + AsyncWrite + Unpin,
{
    let request = format!(
        "GET {} HTTP/1.1\r\n\
         Host: {}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: {PROTOCOL}\r\n\
         User-Agent: tuber-rs/{}\r\n\
         \r\n",
        addr.path,
        addr.host_header(),
        env!("CARGO_PKG_VERSION")
    );
    let url = addr.url();
    let named = |e: io::Error| Error::Io(io::Error::new(e.kind(), format!("{url}: {e}")));
    stream.write_all(request.as_bytes()).await.map_err(named)?;
    stream.flush().await.map_err(named)?;
    let Some(answer) = Answer::read(stream).await.map_err(named)? else {
        return Err(Error::WrongPort(format!(
            "{url} didn't answer in HTTP: if that's tuber's queue port, give it as {}",
            addr.host_port()
        )));
    };
    if answer.status == 101 && answer.upgrades_to_tuber() {
        return Ok(());
    }
    Err(Error::NotUpgraded { status: answer.status, message: format!("{url} {}", answer.meaning()) })
}

/// What a server answered, as far as the client needs it.
struct Answer {
    status: u16,
    /// The status and its reason, as in `401 Unauthorized`.
    text: String,
    headers: Vec<(String, String)>,
}

impl Answer {
    /// Read an answer's head, up to and including its blank line. `None` if it
    /// isn't HTTP, which shows in its first line: tuber's queue port answers
    /// the request as commands, and no headers will follow.
    async fn read<S: AsyncBufRead + Unpin>(stream: &mut S) -> io::Result<Option<Self>> {
        let Some(line) = read_line(stream).await? else {
            return Ok(None);
        };
        let Some((version, text)) = line.split_once(' ') else {
            return Ok(None);
        };
        let code = text.split(' ').next().unwrap_or("");
        let status = match code.parse() {
            Ok(status) if version.starts_with("HTTP/") && code.len() == 3 => status,
            _ => return Ok(None),
        };
        let mut headers = Vec::new();
        loop {
            let Some(line) = read_line(stream).await? else {
                return Ok(None);
            };
            if line.is_empty() {
                return Ok(Some(Self { status, text: text.trim_end().to_string(), headers }));
            }
            if headers.len() == MAX_HEADERS {
                return Ok(None);
            }
            let Some((name, value)) = line.split_once(':') else {
                return Ok(None);
            };
            headers.push((name.to_string(), value.trim().to_string()));
        }
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn upgrades_to_tuber(&self) -> bool {
        self.header("Upgrade").is_some_and(|v| v.split(',').any(|p| p.trim().eq_ignore_ascii_case(PROTOCOL)))
    }

    /// What it answered, and what that likely means, for an error to follow
    /// the address with.
    fn meaning(&self) -> String {
        let hint = match self.status {
            101 => return format!("switched to {:?}, not tuber", self.header("Upgrade").unwrap_or("")),
            // Caddy sends http:// to https://, and a sign-in page is one too.
            300..=399 => match self.header("Location") {
                Some(to) => return format!("answered {:?}, to {to:?}", self.text),
                None => "",
            },
            200..=299 => ": something other than tuber is there",
            401 => ": it wants a credential, which this client can't send yet",
            404 => ": no tuber there. A path replaces /tuber, so behind a proxy's /queues it's /queues/tuber",
            426 => ": the upgrade didn't reach tuber, so a proxy in front may not pass it on",
            503 => ": tuber may be starting or stopping",
            _ => "",
        };
        format!("answered {:?}{hint}", self.text)
    }
}

/// One line of an answer's head, without its line ending; `None` if it isn't
/// text, or is too long to be one.
async fn read_line<S: AsyncBufRead + Unpin>(stream: &mut S) -> io::Result<Option<String>> {
    let mut line = Vec::new();
    (&mut *stream).take(MAX_LINE).read_until(b'\n', &mut line).await?;
    if line.pop() != Some(b'\n') {
        return match line.len() as u64 + 1 {
            MAX_LINE => Ok(None),
            _ => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed before it answered")),
        };
    }
    if line.ends_with(b"\r") {
        line.pop();
    }
    Ok(String::from_utf8(line).ok())
}

#[cfg(test)]
mod tests {
    use crate::{Error, TuberClient};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    const SWITCHED: &str = "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: tuber\r\n\r\n";

    /// A one-connection server that writes `answer`, all at once, when it has
    /// a whole request, then hangs up on its side. Its handle yields
    /// everything the client sent. The address is only `host:port`.
    async fn answering(answer: String) -> (String, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut sent = Vec::new();
            while !sent.ends_with(b"\r\n\r\n") {
                sent.push(stream.read_u8().await.unwrap());
            }
            stream.write_all(answer.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
            stream.read_to_end(&mut sent).await.unwrap();
            String::from_utf8(sent).unwrap()
        });
        (addr, server)
    }

    async fn refused(answer: &str) -> Error {
        let (addr, _server) = answering(answer.to_string()).await;
        match TuberClient::connect(&format!("http://{addr}")).await {
            Ok(_) => panic!("{answer:?} was taken as an upgrade"),
            Err(e) => e,
        }
    }

    /// The reply to the first command is in the same segment as the 101, so
    /// the read that takes in the one takes in the other. A reader made after
    /// the upgrade would lose it.
    #[tokio::test]
    async fn bytes_behind_the_101_are_the_protocols() {
        let (addr, server) = answering(format!("{SWITCHED}USING emails\r\nINSERTED 7\r\n")).await;
        let mut client = TuberClient::connect(&format!("http://{addr}")).await.unwrap();
        client.use_tube("emails").await.unwrap();
        assert_eq!(client.put(0, 0, 60, b"hi").await.unwrap(), 7);
        drop(client);
        let request = format!(
            "GET /tuber HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: tuber\r\n\
             User-Agent: tuber-rs/{}\r\n\r\n",
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(server.await.unwrap(), format!("{request}use emails\r\nput 0 0 60 2\r\nhi\r\n"));
    }

    #[tokio::test]
    async fn a_path_is_asked_for_in_place_of_tubers_own() {
        let (addr, server) = answering(SWITCHED.to_string()).await;
        TuberClient::connect(&format!("http://{addr}/client1/tuber")).await.unwrap();
        assert!(server.await.unwrap().starts_with("GET /client1/tuber HTTP/1.1\r\n"));
    }

    #[tokio::test]
    async fn header_names_and_protocols_are_matched_whatever_their_case() {
        let (addr, _server) = answering("HTTP/1.1 101 OK\nupgrade: h2c, Tuber\n\n".to_string()).await;
        TuberClient::connect(&format!("http://{addr}")).await.unwrap();
    }

    /// Each answer tuber or a proxy can give, whether it's worth trying again,
    /// and what the message has to say.
    #[tokio::test]
    async fn a_refusal_names_its_status_and_whether_to_retry() {
        for (answer, status, persists, says) in [
            ("401 Unauthorized", 401, true, "credential"),
            ("403 Forbidden", 403, true, "403 Forbidden"),
            ("404 Not Found", 404, false, "/queues/tuber"),
            ("426 Upgrade Required\r\nUpgrade: tuber", 426, false, "proxy in front"),
            ("502 Bad Gateway", 502, false, "502 Bad Gateway"),
            ("503 Service Unavailable\r\nRetry-After: 1", 503, false, "starting or stopping"),
            ("200 OK", 200, false, "something other than tuber"),
            ("308 Permanent Redirect\r\nLocation: https://q/tuber", 308, false, "https://q/tuber"),
            ("101 Switching Protocols\r\nUpgrade: websocket", 101, false, "websocket"),
        ] {
            let err = refused(&format!("HTTP/1.1 {answer}\r\n\r\n")).await;
            assert!(matches!(err, Error::NotUpgraded { status: s, .. } if s == status), "{err:?}");
            assert_eq!(err.will_persist(), persists, "{err}");
            assert!(err.is_fatal(), "{err}");
            assert!(err.to_string().contains(says), "{err}");
            assert!(err.to_string().starts_with("http://127.0.0.1:"), "{err}");
        }
    }

    /// A server's text reaches the terminal, so it can't bring escapes.
    #[tokio::test]
    async fn a_refusal_is_printed_without_its_control_characters() {
        let err = refused("HTTP/1.1 302 \x1b[2J\r\nLocation: \x1b]0;x\x07\r\n\r\n").await;
        assert!(!err.to_string().contains(['\x1b', '\x07']), "{err:?}");
    }

    /// tuber's two ports, each given as the other.
    #[tokio::test]
    async fn the_wrong_port_says_how_to_give_it() {
        let err = refused("UNKNOWN_COMMAND\r\nUNKNOWN_COMMAND\r\n").await;
        assert!(matches!(err, Error::WrongPort(_)), "{err:?}");
        assert!(err.to_string().contains("give it as 127.0.0.1:"), "{err}");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n").await.unwrap();
            let _ = stream.read_to_end(&mut Vec::new()).await;
        });
        let mut client = TuberClient::connect(&addr).await.unwrap();
        let err = client.stats().await.unwrap_err();
        assert!(matches!(err, Error::WrongPort(_)), "{err:?}");
        assert!(err.to_string().contains(&format!("http://{addr}")), "{err}");
        assert!(err.will_persist() && err.is_fatal());
        assert!(matches!(client.stats().await, Err(Error::Closed)));
    }

    #[tokio::test]
    async fn an_answer_that_never_comes_or_never_ends_is_given_up_on() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let silent = TuberClient::connect_with_timeout(&addr, Some(Duration::from_millis(50))).await;
        assert!(matches!(silent, Err(Error::Timeout)), "the timeout covers the upgrade");

        let cut_off = refused("HTTP/1.1 101 Switching").await;
        assert!(matches!(cut_off, Error::Io(_)), "{cut_off:?}");
        for endless in [format!("HTTP/1.1 200 {}", "a".repeat(9000)), format!("HTTP/1.1 200 OK\r\n{}", "a: b\r\n".repeat(101))] {
            let err = refused(&endless).await;
            assert!(matches!(err, Error::WrongPort(_)), "{err:?}");
        }
    }
}
