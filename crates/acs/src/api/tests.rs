use super::*;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A control plane on 127.0.0.1 answering with `responses` in order; the
/// task yields the requests it answered.
pub(crate) async fn mock(responses: Vec<String>) -> (Api, tokio::task::JoinHandle<Vec<String>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api = Api::new(&format!("http://{addr}")).unwrap();
    let host = format!("host: {addr}");
    let task = tokio::spawn(async move {
        let total = responses.len();
        let pending = Arc::new(Mutex::new(VecDeque::from(responses)));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut requests = Vec::new();
        while requests.len() < total {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, _) = accepted.unwrap();
                    tokio::spawn(serve(stream, host.clone(), pending.clone(), tx.clone()));
                }
                Some(request) = rx.recv() => requests.push(request),
            }
        }
        requests
    });
    (api, task)
}

/// Answer one request from `Api` with the next queued response. Other local
/// processes probe a test's ephemeral port (a TLS ClientHello and a node
/// `GET /` to `localhost:<port>` were seen), so a connection that isn't an
/// HTTP request for `host` is dropped without using up a response.
async fn serve(
    mut stream: tokio::net::TcpStream,
    host: String,
    pending: Arc<Mutex<VecDeque<String>>>,
    tx: tokio::sync::mpsc::UnboundedSender<String>,
) {
    let mut bytes = Vec::new();
    loop {
        let mut buf = [0; 4096];
        let n = match stream.read(&mut buf).await {
            Ok(n) if n > 0 => n,
            _ => return,
        };
        bytes.extend_from_slice(&buf[..n]);
        let method = bytes.iter().take_while(|b| b.is_ascii_uppercase()).count();
        if bytes.len() > method && (method == 0 || bytes[method] != b' ') {
            return;
        }
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&bytes[..end]);
            let len: usize = headers
                .lines()
                .find_map(|line| {
                    line.to_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse()
                        .ok()
                })
                .unwrap_or(0);
            if !headers.lines().any(|l| l.eq_ignore_ascii_case(&host)) {
                return;
            }
            if bytes.len() >= end + 4 + len {
                break;
            }
        }
    }
    let response = {
        let mut queue = pending.lock().unwrap();
        let response = queue.pop_front();
        if response.is_some() {
            tx.send(String::from_utf8(bytes).unwrap()).unwrap();
        }
        response
    };
    if let Some(response) = response {
        stream.write_all(response.as_bytes()).await.unwrap();
    }
}

pub(crate) fn response(status: u16, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} Test\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    )
}

#[tokio::test]
async fn retries_503_retry_after_preserving_form_and_authorization() {
    let (api, task) = mock(vec![
        response(503, "Retry-After: 1\r\n", "provisioning"),
        response(
            503,
            "Retry-After: 0\r\n",
            r#"{"error":"temporarily_unavailable"}"#,
        ),
        response(200, "", r#"{"ok":true}"#),
    ])
    .await;
    let start = tokio::time::Instant::now();
    let result = api
        .request(
            Method::POST,
            "/device/token",
            Some("secret"),
            json!({"grant_type":"refresh_token","refresh_token":"private"}),
        )
        .await
        .unwrap();
    assert_eq!(result, json!({"ok":true}));
    assert!(
        start.elapsed() >= Duration::from_secs(1),
        "Retry-After was ignored"
    );
    let requests = task.await.unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|r| r == &requests[0]));
    assert!(requests[0].contains("application/x-www-form-urlencoded"));
    assert!(requests[0].contains("authorization: Bearer secret"));
    assert!(requests[0].contains("grant_type=refresh_token"));
}

#[tokio::test]
async fn protocol_errors_are_safe_and_meaningful() {
    for code in [
        "temporarily_unavailable",
        "rate_limited",
        "quota_exceeded",
        "key_in_use",
        "revocation_list_full",
        "unsupported_grant_type",
        "secret_untrusted_text",
    ] {
        let (api, task) = mock(vec![response(
            400,
            "",
            &json!({"error":code,"details":"private"}).to_string(),
        )])
        .await;
        let error = api
            .request(Method::POST, "/device/token", None, json!({}))
            .await
            .unwrap_err()
            .to_string();
        let expected = if code == "secret_untrusted_text" {
            "request_failed"
        } else {
            code
        };
        assert_eq!(error, format!("HTTP 400 {expected}"));
        assert!(!error.contains("private"));
        task.await.unwrap();
    }
}

#[tokio::test]
async fn does_not_retry_other_statuses_or_invalid_retry_after() {
    for (status, header) in [
        (503, ""),
        (503, "Retry-After: garbage\r\n"),
        (400, "Retry-After: 0\r\n"),
        (429, "Retry-After: 0\r\n"),
    ] {
        let (api, task) = mock(vec![response(
            status,
            header,
            r#"{"error":"temporarily_unavailable"}"#,
        )])
        .await;
        let error = api
            .request(
                Method::POST,
                "/v1/agents",
                Some("secret"),
                json!({"id":"bot"}),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("HTTP {status} temporarily_unavailable")
        );
        assert_eq!(task.await.unwrap().len(), 1);
    }
}

#[test]
fn retry_after_supports_dates_and_caps_each_attempt() {
    assert_eq!(retry_delay("600"), Some(Duration::from_secs(10)));
    assert_eq!(retry_delay("0"), Some(Duration::ZERO));
    let future = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(600));
    assert_eq!(retry_delay(&future), Some(Duration::from_secs(10)));
    assert_eq!(
        retry_delay("Thu, 01 Jan 1970 00:00:00 GMT"),
        Some(Duration::ZERO)
    );
    assert_eq!(retry_delay("invalid"), None);
}

#[tokio::test]
async fn retry_wait_cannot_exceed_total_deadline() {
    let (api, task) = mock(vec![response(
        503,
        "Retry-After: 600\r\n",
        r#"{"error":"temporarily_unavailable"}"#,
    )])
    .await;
    let deadline = Instant::now() + Duration::from_secs(1);
    let error = api
        .request_until(Method::POST, "/v1/agents", None, json!({}), deadline)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "HTTP 503 temporarily_unavailable");
    assert!(Instant::now() < deadline);
    assert_eq!(task.await.unwrap().len(), 1);
}

use crate::prop_support::{config, nasty_string};
use proptest::prelude::*;

/// Retry-After values: integers (some padded, signed or fractional), HTTP
/// dates in the past and future, and anything else.
fn retry_after() -> impl Strategy<Value = String> {
    prop_oneof![
        any::<u64>().prop_map(|n| n.to_string()),
        (0_u64..253_402_300_800).prop_map(|secs| {
            httpdate::fmt_http_date(std::time::UNIX_EPOCH + Duration::from_secs(secs))
        }),
        "[ \t]{0,2}[+-]?[0-9]{1,25}(\\.[0-9])?[ \t]{0,2}",
        nasty_string(),
    ]
}

/// Loopback hosts as typed; the URL parser turns `127.1`, `2130706433` and
/// `0x7f.0.0.1` into 127.0.0.1.
const LOOPBACK: &[&str] = &[
    "localhost",
    "LocalHost",
    "127.0.0.1",
    "[::1]",
    "[0:0:0:0:0:0:0:1]",
    "127.1",
    "2130706433",
    "0x7f.0.0.1",
];

/// Hosts that aren't loopback, some only just.
const ELSEWHERE: &[&str] = &[
    "127.0.0.2",
    "[::ffff:127.0.0.1]",
    "[::]",
    "0.0.0.0",
    "localhost.",
    "localhost.evil.example",
    "127.0.0.1.nip.io",
    "acs.example",
    "xn--acs-9la.example",
];

const PATHS: &[&str] = &["", "/", "//", "/base", "/base/", "\\", "/a b", " ", "\t"];

/// `options[0]` half of the time, else any of the others.
fn mostly(options: &'static [&'static str]) -> impl Strategy<Value = &'static str> {
    prop_oneof![Just(options[0]), prop::sample::select(&options[1..])]
}

fn host() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        prop::sample::select(LOOPBACK),
        prop::sample::select(ELSEWHERE)
    ]
}

fn port() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        (0_u32..70_000).prop_map(|p| format!(":{p}"))
    ]
}

fn control_plane_url() -> impl Strategy<Value = String> {
    (
        prop::sample::select(&["https", "http", "HTTPS", "HtTp", "ws", "ftp", "file"][..]),
        mostly(&["//", "", "/", "///", "\\\\"]),
        mostly(&["", "user@", "user:pw@", ":pw@", "@"]),
        host(),
        port(),
        prop::sample::select(PATHS),
        mostly(&["", "?", "?x=1", "#", "#f", "?x#f"]),
    )
        .prop_map(|(scheme, slashes, user, host, port, path, rest)| {
            format!("{scheme}:{slashes}{user}{host}{port}{path}{rest}")
        })
}

/// URLs `Api::new` accepts, in many spellings: HTTPS anywhere, HTTP to
/// loopback.
fn accepted_url() -> impl Strategy<Value = String> {
    let target = prop_oneof![
        (prop::sample::select(&["https", "HTTPS"][..]), host()),
        (
            prop::sample::select(&["http", "HtTp"][..]),
            prop::sample::select(LOOPBACK)
        ),
    ];
    (
        target,
        mostly(&["//", "", "/", "///", "\\\\"]),
        port(),
        prop::sample::select(PATHS),
    )
        .prop_map(|((scheme, host), slashes, port, path)| {
            format!("{scheme}:{slashes}{host}{port}{path}")
        })
        .prop_filter("a valid port", |s| Api::new(s).is_ok())
}

/// The transport rule, from the URL's parsed host (not the text `Api::new`
/// matches): HTTPS, or HTTP to a loopback address; no userinfo, query or
/// fragment.
fn allowed(server: &str) -> bool {
    use std::net::{Ipv4Addr, Ipv6Addr};
    let Ok(url) = Url::parse(server) else {
        return false;
    };
    let loopback = match url.host_str() {
        Some(h) if h.starts_with('[') => h[1..h.len() - 1]
            .parse::<Ipv6Addr>()
            .is_ok_and(|ip| ip == Ipv6Addr::LOCALHOST),
        Some(h) => h == "localhost" || h.parse::<Ipv4Addr>() == Ok(Ipv4Addr::LOCALHOST),
        None => false,
    };
    (url.scheme() == "https" || (url.scheme() == "http" && loopback))
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn retry_delay_never_exceeds_ten_seconds(header in retry_after()) {
        if let Some(delay) = retry_delay(&header) {
            prop_assert!(delay <= Duration::from_secs(10));
        }
    }

    #[test]
    fn retry_delay_takes_decimal_seconds_up_to_ten(n in any::<u64>(), pad in "[ \t]{0,3}") {
        let delay = retry_delay(&format!("{pad}{n}{pad}"));
        prop_assert_eq!(delay, Some(Duration::from_secs(n.min(10))));
    }

    #[test]
    fn control_plane_urls_follow_the_transport_rule(
        server in prop_oneof![3 => control_plane_url(), 1 => nasty_string()],
    ) {
        prop_assert_eq!(Api::new(&server).is_ok(), allowed(&server), "{:?}", server);
    }

    /// Every request goes to the origin the user named, whatever the path.
    #[test]
    fn requests_keep_the_control_plane_origin(
        server in accepted_url(),
        path in nasty_string().prop_map(|p| format!("/{p}")),
    ) {
        let api = Api::new(&server).unwrap();
        let origin = Url::parse(&server).unwrap().origin();
        if let Ok(url) = Url::parse(&api.url(&path)) {
            prop_assert_eq!(url.origin(), origin, "{:?} + {:?}", server, path);
            prop_assert!(url.username().is_empty() && url.password().is_none());
        }
    }
}
