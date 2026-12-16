//! The request head of a bridge connection: what counts as one, and waiting
//! for it without reading it.
//!
//! The head is only peeked. The WebSocket handshake and the static server
//! read it from the socket themselves, so by the time they run it is all
//! there and neither of them waits for the client.
//!
//! [`check`] looks at everything received so far and answers at the first
//! byte that can't belong to a request head. A request that starts with a
//! blank line, a space or a TLS hello is therefore refused when that byte
//! arrives, not when a deadline runs out. It is deliberately stricter than
//! the handshake's parser, which skips leading blank lines and takes a bare
//! `\n` as a line end: a head this accepts is one the parser can finish
//! without more input. (RFC 9112 lets a server skip a blank line before the
//! request line, for what a client left behind on a connection it reuses.
//! The bridge serves one request per connection, so nothing can be.)

use std::time::Duration;
use tokio::io::Interest;
use tokio::net::TcpStream;

/// How soon a head that is still incomplete is looked at again, at first
/// and at most: the pause doubles in between. Peeked bytes stay readable,
/// so the socket can't signal that more arrived.
const FIRST_POLL: Duration = Duration::from_millis(5);
const SLOWEST_POLL: Duration = Duration::from_millis(80);
/// Longest method name (`OPTIONS` is 7).
const MAX_METHOD: usize = 16;
/// Longest request target. The bridge's paths and `?token=` are far
/// shorter, and the request line has to fit the 4 KiB the routing code
/// looks at.
const MAX_TARGET: usize = 2048;

/// Why a connection has no usable request head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ws_bridge) enum BadHead {
    /// A byte that can't be part of a request head; the text says where.
    Malformed(&'static str),
    /// No end of the head within the size limit.
    TooLarge,
    /// The client went away before the head was complete.
    Closed,
}

/// Where the parser is in the head.
#[derive(Clone, Copy)]
enum At {
    Method(usize),
    Target(usize),
    Version(usize),
    /// After the `\r` of a line: only `\n` may follow.
    LineFeed,
    /// At the start of a header line, or of the empty line that ends the head.
    LineStart,
    HeaderName,
    HeaderValue,
    /// After the `\r` of the empty line.
    LastLineFeed,
}

/// Length of the request head `bytes` starts with, `None` while it is still
/// incomplete, or the reason it never will be one. `max` is the size limit.
///
/// A head is `METHOD /target HTTP/1.x`, then `name: value` lines, then an
/// empty line, every line ending in `\r\n`.
pub(in crate::ws_bridge) fn check(bytes: &[u8], max: usize) -> Result<Option<usize>, BadHead> {
    const VERSION: &[u8] = b"HTTP/1.";
    let mut at = At::Method(0);
    for (i, &b) in bytes.iter().enumerate().take(max) {
        at = match (at, b) {
            (At::Method(n), b'A'..=b'Z') if n < MAX_METHOD => At::Method(n + 1),
            (At::Method(n), b' ') if n > 0 => At::Target(0),
            (At::Method(_), _) => return Err(BadHead::Malformed("no method at the start")),

            (At::Target(0), b'/') => At::Target(1),
            (At::Target(n), b' ') if n > 0 => At::Version(0),
            (At::Target(n), 0x21..=0x7e) if n > 0 && n < MAX_TARGET => At::Target(n + 1),
            (At::Target(n), 0x21..=0x7e) if n >= MAX_TARGET => {
                return Err(BadHead::Malformed("request target too long"))
            }
            (At::Target(_), _) => return Err(BadHead::Malformed("bad request target")),

            (At::Version(n), _) if n < VERSION.len() && b == VERSION[n] => At::Version(n + 1),
            (At::Version(n), b'0' | b'1') if n == VERSION.len() => At::Version(n + 1),
            (At::Version(n), b'\r') if n == VERSION.len() + 1 => At::LineFeed,
            (At::Version(_), _) => return Err(BadHead::Malformed("bad HTTP version")),

            (At::LineFeed, b'\n') => At::LineStart,
            (At::LineFeed, _) => return Err(BadHead::Malformed("bad line ending")),

            (At::LineStart, b'\r') => At::LastLineFeed,
            (At::LineStart, _) if is_token(b) => At::HeaderName,
            (At::LineStart, _) => return Err(BadHead::Malformed("bad header line")),

            (At::HeaderName, b':') => At::HeaderValue,
            (At::HeaderName, _) if is_token(b) => At::HeaderName,
            (At::HeaderName, _) => return Err(BadHead::Malformed("bad header name")),

            (At::HeaderValue, b'\r') => At::LineFeed,
            (At::HeaderValue, b'\t' | 0x20..=0x7e | 0x80..=0xff) => At::HeaderValue,
            (At::HeaderValue, _) => return Err(BadHead::Malformed("bad header value")),

            (At::LastLineFeed, b'\n') => return Ok(Some(i + 1)),
            (At::LastLineFeed, _) => return Err(BadHead::Malformed("bad line ending")),
        };
    }
    if bytes.len() >= max {
        return Err(BadHead::TooLarge);
    }
    Ok(None)
}

/// A character of a method or header name (RFC 9110 `tchar`).
fn is_token(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// Wait until `stream` holds one complete request head of at most `max`
/// bytes, leaving it unread. The caller bounds the wait.
pub(in crate::ws_bridge) async fn wait(stream: &TcpStream, max: usize) -> Result<(), BadHead> {
    let mut buf = vec![0u8; max];
    let mut pause = FIRST_POLL;
    let mut client_done = false;
    loop {
        let n = match stream.peek(&mut buf).await {
            Ok(n) if n > 0 => n,
            _ => return Err(BadHead::Closed),
        };
        if check(&buf[..n], max)?.is_some() {
            return Ok(());
        }
        if client_done {
            // That was everything it will ever send.
            return Err(BadHead::Closed);
        }
        // With bytes waiting, `peek` never reports the end of the stream.
        // When the client has stopped sending for good, look once more (the
        // rest of the head may have come in with the close) and then stop.
        client_done = matches!(
            stream.ready(Interest::READABLE).await,
            Ok(ready) if ready.is_read_closed()
        );
        if !client_done {
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(SLOWEST_POLL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    const MAX: usize = 16 * 1024;
    /// What Chrome sends for the visualizer's WebSocket.
    const BROWSER: &[u8] = b"GET /ws?token=s3cr3t%2B%2F HTTP/1.1\r\nHost: 127.0.0.1:9191\r\n\
        Connection: Upgrade\r\nPragma: no-cache\r\nUpgrade: websocket\r\n\
        Origin: http://127.0.0.1:9191\r\nSec-WebSocket-Version: 13\r\n\
        User-Agent: Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko)\r\n\
        Accept-Language: de-DE,de;q=0.9,en;q=0.8\r\nCookie: a=\"b\"; c=d%20e; n=\xc3\xa9\r\n\
        Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
        Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\n\r\n";

    #[test]
    fn complete_heads_report_their_length() {
        for head in [
            &b"GET / HTTP/1.1\r\n\r\n"[..],
            b"GET /index.html HTTP/1.0\r\n\r\n",
            b"HEAD /js/ws.js?v=1#x HTTP/1.1\r\nHost: x\r\n\r\n",
            b"GET /ws HTTP/1.1\r\nX-Empty:\r\nX-Tab:\ta \tb\r\n\r\n",
            BROWSER,
        ] {
            assert_eq!(check(head, MAX), Ok(Some(head.len())), "{head:?}");
            // What follows the head is not looked at.
            let mut more = head.to_vec();
            more.extend_from_slice(b"\r\n\r\n\0garbage");
            assert_eq!(check(&more, MAX), Ok(Some(head.len())));
        }
    }

    #[test]
    fn every_prefix_of_a_head_is_incomplete_not_wrong() {
        for cut in 0..BROWSER.len() {
            assert_eq!(check(&BROWSER[..cut], MAX), Ok(None), "cut at {cut}");
        }
    }

    #[test]
    fn a_request_that_does_not_start_with_a_method_is_refused_at_its_first_byte() {
        // R2: the handshake's parser skips leading blank lines, so these
        // used to count as a head that had arrived.
        for start in [
            &b"\r"[..],
            b"\n",
            b"\r\n",
            b"\r\n\r\n",
            b"\n\n",
            b" ",
            b"\t",
            b"\0",
            b"\x16\x03\x01", // a TLS hello on the plain port
            b"get",
            b"\xef\xbb\xbfGET",
        ] {
            let wrong = check(start, MAX);
            assert!(matches!(wrong, Err(BadHead::Malformed(_))), "{start:?}");
            // The rest of the request doesn't change that.
            let mut whole = start.to_vec();
            whole.extend_from_slice(b"GET /ws HTTP/1.1\r\nUpgrade: websocket\r\n\r\n");
            assert_eq!(check(&whole, MAX), wrong, "{start:?}");
        }
    }

    #[test]
    fn malformed_heads_are_refused_where_they_go_wrong() {
        for bad in [
            &b"GET  / HTTP/1.1\r\n"[..], // two spaces
            b"GET ws HTTP/1.1\r\n",      // target without `/`
            b"GET * HTTP/1.1\r\n",
            b"GET http://x/ HTTP/1.1\r\n",
            b"GET /a\x7fb HTTP/1.1\r\n",
            b"GET /\xc3\xa9 HTTP/1.1\r\n",
            b"GET / HTTP/2.0\r\n",
            b"GET / HTTP/1.2\r\n",
            b"GET / http/1.1\r\n",
            b"GET / HTTP/1.1 \r\n",
            b"GET / HTTP/1.1\n", // bare LF
            b"GET / HTTP/1.1\r\r\n",
            b"GET / HTTP/1.1\r\nHost: x\n",
            b"GET / HTTP/1.1\r\nHost: x\r\n\n",
            b"GET / HTTP/1.1\r\nHost: x\r\n\rX",
            b"GET / HTTP/1.1\r\n Host: x\r\n", // folded line
            b"GET / HTTP/1.1\r\nHo st: x\r\n",
            b"GET / HTTP/1.1\r\n: x\r\n",
            b"GET / HTTP/1.1\r\nHost\r\n", // no colon
            b"GET / HTTP/1.1\r\nHost: a\0b\r\n",
            b"GET / HTTP/1.1\r\nHost: a\x7f\r\n",
            b"ABCDEFGHIJKLMNOPQ / HTTP/1.1\r\n", // 17-letter method
        ] {
            assert!(
                matches!(check(bad, MAX), Err(BadHead::Malformed(_))),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn a_request_target_has_a_length_limit_of_its_own() {
        let request = |target_len: usize| {
            let mut head = b"GET /".to_vec();
            head.resize(4 + target_len, b'a');
            head.extend_from_slice(b" HTTP/1.1\r\n\r\n");
            head
        };
        let fits = request(MAX_TARGET);
        assert_eq!(check(&fits, MAX), Ok(Some(fits.len())));
        let wrong = check(&request(MAX_TARGET + 1), MAX);
        assert!(matches!(wrong, Err(BadHead::Malformed(_))), "{wrong:?}");
        // Refused at the byte that makes it too long, not at the end.
        assert_eq!(check(&request(3000)[..4 + MAX_TARGET + 1], MAX), wrong);
    }

    #[test]
    fn a_head_may_be_exactly_the_limit_and_not_a_byte_more() {
        let head = |len: usize| {
            let mut h = b"GET / HTTP/1.1\r\nX-Pad: ".to_vec();
            h.resize(len - 4, b'a');
            h.extend_from_slice(b"\r\n\r\n");
            h
        };
        assert_eq!(check(&head(256), 256), Ok(Some(256)));
        assert_eq!(check(&head(257), 256), Err(BadHead::TooLarge));
        // Too large as soon as the limit is reached without an end ...
        assert_eq!(check(&head(257)[..256], 256), Err(BadHead::TooLarge));
        // ... and merely incomplete before that.
        assert_eq!(check(&head(257)[..255], 256), Ok(None));
    }

    async fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        (client, listener.accept().await.unwrap().0)
    }

    #[tokio::test]
    async fn wait_returns_once_the_head_is_in_and_leaves_it_unread() {
        use tokio::io::AsyncReadExt;
        let (mut client, mut server) = pair().await;
        let (first, rest) = BROWSER.split_at(40);
        client.write_all(first).await.unwrap();
        let waiting = tokio::spawn(async move {
            let got = wait(&server, MAX).await;
            let mut head = vec![0u8; BROWSER.len()];
            server.read_exact(&mut head).await.unwrap();
            (got, head)
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished(), "an incomplete head is not a head");
        client.write_all(rest).await.unwrap();
        let (got, head) = waiting.await.unwrap();
        assert_eq!(got, Ok(()));
        assert_eq!(head, BROWSER);
    }

    #[tokio::test]
    async fn wait_refuses_a_blank_line_without_waiting_for_more() {
        for start in [&b"\r\n"[..], b" ", b"\n\n", b"\r\n\r\nGET /ws HTTP/1.1\r\n"] {
            let (mut client, server) = pair().await;
            client.write_all(start).await.unwrap();
            // The client stays connected and sends nothing more.
            let got = tokio::time::timeout(Duration::from_secs(5), wait(&server, MAX)).await;
            assert!(matches!(got, Ok(Err(BadHead::Malformed(_)))), "{start:?}");
        }
    }

    #[tokio::test]
    async fn wait_refuses_a_head_over_the_limit() {
        let (mut client, server) = pair().await;
        let mut head = b"GET /ws HTTP/1.1\r\nX-Pad: ".to_vec();
        head.resize(600, b'a');
        client.write_all(&head).await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), wait(&server, 512)).await;
        assert_eq!(got, Ok(Err(BadHead::TooLarge)));
    }

    #[tokio::test]
    async fn wait_ends_when_the_client_goes_away() {
        // Nothing sent, then closed.
        let (client, server) = pair().await;
        drop(client);
        let got = tokio::time::timeout(Duration::from_secs(5), wait(&server, MAX)).await;
        assert_eq!(got, Ok(Err(BadHead::Closed)));

        // Half a head, then the client stops sending for good.
        let (mut client, server) = pair().await;
        client
            .write_all(b"GET /ws HTTP/1.1\r\nHost: x\r\n")
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), wait(&server, MAX)).await;
        assert_eq!(got, Ok(Err(BadHead::Closed)));
    }

    #[tokio::test]
    async fn a_client_that_stops_sending_after_its_whole_head_is_served() {
        // The whole head and then the close, as `printf ... | nc` does.
        let (mut client, server) = pair().await;
        client.write_all(BROWSER).await.unwrap();
        client.shutdown().await.unwrap();
        assert_eq!(wait(&server, MAX).await, Ok(()));

        // The rest of the head arrives together with the close, while the
        // first half is being waited on.
        for _ in 0..20 {
            let (mut client, server) = pair().await;
            let (first, rest) = BROWSER.split_at(100);
            client.write_all(first).await.unwrap();
            let waiting = tokio::spawn(async move { wait(&server, MAX).await });
            tokio::task::yield_now().await;
            client.write_all(rest).await.unwrap();
            client.shutdown().await.unwrap();
            assert_eq!(waiting.await.unwrap(), Ok(()));
        }
    }
}
