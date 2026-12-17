//! Hostile input reaching `acs` from its environment or the control plane:
//! proxies, values written into a systemd unit, and lifetimes that overflow.
use serde_json::json;
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

/// `acs` with private state in `home`, no keychain, and no proxy, control
/// plane or credential inherited from the caller's environment.
fn acs(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_acs"));
    cmd.env("ACS_HOME", home).env("ACS_NO_KEYRING", "1");
    for var in [
        "ACS_SERVER",
        "ACS_SERVICE_KEY",
        "ACS_TENANT",
        "ACS_DEVICE_NAME",
        "REQUEST_METHOD",
    ] {
        cmd.env_remove(var);
    }
    for var in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
        cmd.env_remove(var).env_remove(var.to_lowercase());
    }
    cmd
}

/// An HTTP server on 127.0.0.1 that records every request and answers it
/// with `respond(own address, request line)`.
struct Server {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start(respond: impl Fn(SocketAddr, &str) -> String + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (seen, respond) = (requests.clone(), Arc::new(respond));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (seen, respond) = (seen.clone(), respond.clone());
                std::thread::spawn(move || {
                    let mut stream = stream;
                    // Other local processes probe ephemeral ports; anything
                    // that isn't one whole HTTP request is dropped.
                    if let Some(request) = read_request(&mut stream) {
                        let line = request.lines().next().unwrap_or_default().to_owned();
                        seen.lock().unwrap().push(request);
                        let _ = stream.write_all(respond(addr, &line).as_bytes());
                    }
                });
            }
        });
        Server { addr, requests }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn saw(&self, text: &str) -> bool {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.contains(text))
    }
}

fn read_request(stream: &mut TcpStream) -> Option<String> {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut bytes = Vec::new();
    let mut buf = [0; 4096];
    loop {
        let n = stream.read(&mut buf).ok().filter(|n| *n > 0)?;
        bytes.extend_from_slice(&buf[..n]);
        let end = bytes.windows(4).position(|w| w == b"\r\n\r\n");
        if let Some(end) = end {
            let head = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
            let length: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                .unwrap_or(0);
            if bytes.len() >= end + 4 + length {
                return String::from_utf8(bytes).ok();
            }
        }
    }
}

fn reply(status: u16, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} Test\r\nConnection: close\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn login_to_a_loopback_control_plane_never_goes_through_a_proxy() {
    // Regression: HTTP_PROXY/ALL_PROXY applied to the loopback HTTP control
    // plane too, so the service key and tokens crossed the proxy in cleartext.
    let proxy = Server::start(|_, _| reply(502, "{}"));
    let control = Server::start(|_, _| reply(400, r#"{"error":"invalid_grant"}"#));
    let home = tempfile::tempdir().unwrap();
    let mut cmd = acs(home.path());
    for var in ["HTTP_PROXY", "ALL_PROXY"] {
        cmd.env(var, proxy.url())
            .env(var.to_lowercase(), proxy.url());
    }
    let out = cmd
        .args([
            "login",
            "--server",
            &control.url(),
            "--key",
            "service-key-1",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("HTTP 400 invalid_grant"), "{stderr}");
    assert!(!proxy.saw("service-key-1"), "the proxy saw the service key");
    assert!(control.saw("service-key-1"));
}

#[test]
fn login_accepts_a_token_lifetime_that_would_overflow() {
    // Regression: `now + expires_in` overflowed, which panics in debug builds.
    let token = json!({
        "access_token": "access", "refresh_token": "refresh", "expires_in": u64::MAX,
        "tenant": "T", "device": "d", "nats_url": "nats://127.0.0.1:4222",
    });
    let control = Server::start(move |_, _| reply(200, &token.to_string()));
    let home = tempfile::tempdir().unwrap();
    let out = acs(home.path())
        .args(["login", "--server", &control.url(), "--key", "k"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Logged in: tenant T device d"), "{stdout}");
}

#[test]
fn device_login_bounds_the_link_lifetime_the_server_sends() {
    // Regression: an `expires_in` near u64::MAX overflowed `now + lifetime`
    // (a panic in debug builds); `interval` 0 must still poll once a second.
    let control = Server::start(|addr, line| {
        if line.starts_with("POST /device/code ") {
            let code = json!({
                "device_code": "dc", "user_code": "U", "expires_in": u64::MAX, "interval": 0,
                "verification_uri_complete": format!("http://{addr}/verify?code=U"),
            });
            reply(200, &code.to_string())
        } else {
            reply(400, r#"{"error":"access_denied"}"#)
        }
    });
    let home = tempfile::tempdir().unwrap();
    let out = acs(home.path())
        .args(["login", "--headless", "--device-name", "test"])
        .args(["--server", &control.url()])
        .output()
        .unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stdout.contains("(the link expires in 60 min)"), "{stdout}");
    assert!(stderr.contains("sign-in was denied"), "{stderr}");
}

#[cfg(target_os = "linux")]
#[test]
fn up_refuses_a_state_directory_that_would_add_unit_directives() {
    // Regression: ACS_HOME went into the systemd unit as is, so a newline in
    // it started directives of its own (ExecStartPre= runs as the user).
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let (home, bin) = (dir.path().join("home"), dir.path().join("bin"));
    std::fs::create_dir_all(&bin).unwrap();
    // A failing systemctl: nothing is installed or started for real.
    let systemctl = bin.join("systemctl");
    std::fs::write(&systemctl, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();
    let state = dir.path().join("acs\nExecStartPre=/bin/false\n#");
    std::fs::create_dir_all(&state).unwrap();
    let device = json!({
        "server": "https://acs.example", "tenant": "T", "device": "d",
        "nats_url": "nats://127.0.0.1:4222", "access_token": "", "access_expires_at": 0,
        "tenants": [{"tenant": "T", "personal": true}],
    });
    std::fs::write(state.join("device.json"), device.to_string()).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = acs(&state)
        .arg("up")
        .env("HOME", &home)
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let unit = home.join(".config/systemd/user/acs.service");
    let unit = std::fs::read_to_string(unit).unwrap_or_default();
    assert!(
        !unit.lines().any(|l| l.starts_with("ExecStartPre")),
        "{unit}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("control character"), "{stderr}");
}
