use nats_hub::MetricsCollector;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// Scrapes served at once. More are closed unanswered: a scraper retries,
/// and a flood of connections can't take a thread each.
const MAX_SCRAPES: usize = 16;
/// How long a client may take to send its request line, or to read the reply.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Spawn a minimal HTTP/1.0 server that responds to `GET /metrics` with the
/// Prometheus text exposition format: the router's counters followed by the
/// audit log's (`nats_hub_security_events_total`). Uses only `std::net` — no
/// framework. Runs on a dedicated OS thread; clones the
/// `Arc<MetricsCollector>` so it reads live counters.
///
/// The endpoint has no authentication, like any Prometheus target: it is
/// meant for loopback or a private interface.
pub(super) fn spawn_metrics_server(addr: String, metrics: Arc<MetricsCollector>) {
    thread::spawn(move || {
        let listener = match TcpListener::bind(&addr) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("[hub-server] metrics: failed to bind {addr}: {e}");
                return;
            }
        };
        eprintln!("[hub-server] metrics endpoint listening on http://{addr}/metrics");
        if !listener
            .local_addr()
            .is_ok_and(|bound: SocketAddr| bound.ip().is_loopback())
        {
            eprintln!(
                "[hub-server] metrics: {addr} is not loopback and /metrics is unauthenticated; \
                 keep it on a private interface"
            );
        }
        let active = Arc::new(AtomicUsize::new(0));
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            if active.fetch_add(1, Ordering::AcqRel) >= MAX_SCRAPES {
                active.fetch_sub(1, Ordering::AcqRel);
                continue; // dropping the stream closes it
            }
            let (metrics, slot) = (metrics.clone(), active.clone());
            // Its own thread, so a slow client can't hold up the accept loop.
            let spawned = thread::Builder::new()
                .name("metrics-http".into())
                .spawn(move || {
                    handle_metrics_conn(&mut stream, &metrics, IO_TIMEOUT);
                    slot.fetch_sub(1, Ordering::AcqRel);
                });
            if spawned.is_err() {
                active.fetch_sub(1, Ordering::AcqRel);
            }
        }
    });
}

fn handle_metrics_conn(stream: &mut TcpStream, metrics: &MetricsCollector, io_timeout: Duration) {
    // Without these a client that connects and says nothing would hold its
    // thread (and one of the MAX_SCRAPES slots) forever.
    let _ = stream.set_read_timeout(Some(io_timeout));
    let _ = stream.set_write_timeout(Some(io_timeout));
    let mut buf = [0u8; 1024];
    // Read just enough to see the request line.
    let n = stream.read(&mut buf).unwrap_or(0);
    let request = String::from_utf8_lossy(&buf[..n]);
    let (status, extra, body) = respond_to(&request, metrics);
    let response = format!(
        "HTTP/1.0 {status}\r\nContent-Type: text/plain; version=0.0.4\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// `(status line, extra header lines, body)` for a raw request.
fn respond_to(request: &str, metrics: &MetricsCollector) -> (&'static str, &'static str, String) {
    let mut line = request.lines().next().unwrap_or("").split_whitespace();
    let (method, target) = (line.next().unwrap_or(""), line.next().unwrap_or(""));
    let path = target.split(['?', '#']).next().unwrap_or("");
    match (method, path) {
        ("GET", "/metrics") => {
            let mut body = metrics.render_prometheus();
            body.push_str(&nats_hub::audit::global().render_prometheus());
            ("200 OK", "", body)
        }
        ("HEAD", "/metrics") => ("200 OK", "", String::new()),
        (_, "/metrics") => (
            "405 Method Not Allowed",
            "Allow: GET, HEAD\r\n",
            String::new(),
        ),
        ("", _) => ("400 Bad Request", "", String::new()),
        _ => ("404 Not Found", "", String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_get_and_head_on_the_metrics_path_are_served() {
        let metrics = MetricsCollector::default();
        let (status, _, body) = respond_to("GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n", &metrics);
        assert_eq!(status, "200 OK");
        // The router's counters and the audit log's, in one scrape.
        assert!(body.contains("natshub_messages_total 0\n"));
        assert!(body.contains("nats_hub_agents_online 0\n"));
        assert!(body.contains("nats_hub_security_events_total{event=\"auth_failure\""));
        assert!(body.contains("nats_hub_audit_dropped_total "));

        assert_eq!(
            respond_to("GET /metrics?x=1 HTTP/1.1\r\n", &metrics).0,
            "200 OK"
        );
        let (status, _, body) = respond_to("HEAD /metrics HTTP/1.1\r\n", &metrics);
        assert_eq!((status, body.as_str()), ("200 OK", ""));
        let (status, extra, _) = respond_to("POST /metrics HTTP/1.1\r\n", &metrics);
        assert_eq!(
            (status, extra),
            ("405 Method Not Allowed", "Allow: GET, HEAD\r\n")
        );
        assert_eq!(
            respond_to("GET / HTTP/1.1\r\n", &metrics).0,
            "404 Not Found"
        );
        assert_eq!(
            respond_to("GET /metricsx HTTP/1.1\r\n", &metrics).0,
            "404 Not Found"
        );
        assert_eq!(respond_to("", &metrics).0, "400 Bad Request");
    }

    #[test]
    fn a_silent_client_is_cut_off_and_the_next_scrape_is_served() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let metrics = Arc::new(MetricsCollector::default());
        let server = {
            let metrics = metrics.clone();
            thread::spawn(move || {
                // One connection at a time: the scrape below is only answered
                // if the silent client ahead of it is given up on.
                for _ in 0..2 {
                    let (mut stream, _) = listener.accept().unwrap();
                    handle_metrics_conn(&mut stream, &metrics, Duration::from_millis(200));
                }
            })
        };
        let mut silent = TcpStream::connect(addr).unwrap(); // never sends a byte
        let mut scraper = TcpStream::connect(addr).unwrap();
        scraper.write_all(b"GET /metrics HTTP/1.0\r\n\r\n").unwrap();
        let mut reply = String::new();
        scraper.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.0 200 OK\r\n"), "{reply}");
        assert!(reply.contains("natshub_messages_total"));
        server.join().unwrap();
        let mut refused = String::new();
        silent.read_to_string(&mut refused).unwrap();
        assert!(refused.starts_with("HTTP/1.0 400 Bad Request"), "{refused}");
    }
}
