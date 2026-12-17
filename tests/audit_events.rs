//! Live: what hub-server refuses or drops shows up in its audit log and in
//! `/metrics` (docs/AUDIT_LOG.md).
//!
//! A private nats-server + hub-server (bound identity, an API admin, a
//! manifest writer, a 1 s agent liveness TTL, a token-gated WS bridge)
//! writes its audit log to a file. The test provokes one event of each
//! class, then reads the file and scrapes `/metrics`. Needs `nats-server`
//! (PATH or `.tools/bin/`); skips otherwise.

mod delivery_support;

use delivery_support::{free_port, hub_server_bin, nats_server_bin, STACK_LOCK};
use nats_hub::{ApiClient, Envelope, HubClient, MessageKind};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

const WS_TOKEN: &str = "audit-test-ws-token-7f3a9c";

struct Hub {
    _tmp: tempfile::TempDir,
    _nats: Child,
    hub: Child,
    url: String,
    audit: PathBuf,
    metrics: u16,
    ws: u16,
}

impl Hub {
    /// A hub that refuses a lot: bound identity only, an API admin, a
    /// manifest writer (so the accept policy applies) and a WS token.
    async fn guarded() -> Option<Self> {
        Self::start(
            &[
                "--require-bound-identity",
                "--api-admin",
                "admin-1",
                "--manifest-writer",
                "writer-1",
            ],
            false,
        )
        .await
    }

    /// A hub routing from the JetStream ingress stream.
    async fn durable() -> Option<Self> {
        Self::start(&["--durable"], true).await
    }

    async fn start(flags: &[&str], jetstream: bool) -> Option<Self> {
        let nats_bin = nats_server_bin()?;
        let tmp = tempfile::tempdir().ok()?;
        let (port, metrics, ws) = (free_port(), free_port(), free_port());
        let mut nats = Command::new(nats_bin);
        nats.args(["-a", "127.0.0.1", "-p", &port.to_string()]);
        if jetstream {
            nats.args(["-js", "-sd"]).arg(tmp.path().join("js"));
        }
        let nats = nats
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        for _ in 0..100 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let url = format!("nats://127.0.0.1:{port}");
        let audit = tmp.path().join("audit.jsonl");
        let mut cmd = Command::new(hub_server_bin());
        cmd.args(["--nats-url", &url, "--db-path"])
            .arg(tmp.path().join("db"))
            .args(flags)
            .args(["--tenant", "T_AUDIT", "--agent-liveness-secs", "1"])
            .args(["--metrics-addr", &format!("127.0.0.1:{metrics}")])
            .args([
                "--ws-addr",
                &format!("127.0.0.1:{ws}"),
                "--ws-token",
                WS_TOKEN,
            ])
            .arg("--audit-log")
            .arg(&audit)
            // Only the flags above configure this hub.
            .env_remove("NATS_HUB_AUDIT_LOG")
            .env_remove("NATS_HUB_TENANT")
            .env_remove("NATS_HUB_API_ADMINS")
            .env_remove("NATS_HUB_MANIFEST_WRITERS")
            .env_remove("NATS_HUB_AGENT_LIVENESS_SECS")
            .env("RUST_LOG", "error")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut hub = cmd.spawn().expect("spawn hub-server");
        wait_broadcast_routing(&url, &mut hub).await;
        Some(Self {
            _tmp: tmp,
            _nats: nats,
            hub,
            url,
            audit,
            metrics,
            ws,
        })
    }

    fn lines(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.audit)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).expect("an audit line is one JSON object"))
            .collect()
    }

    fn of(&self, reason: &str) -> Vec<Value> {
        self.lines()
            .into_iter()
            .filter(|l| l["reason"] == reason)
            .collect()
    }

    /// Wait until the audit file holds `at_least` lines for `reason`.
    async fn expect(&self, event: &str, reason: &str, at_least: usize) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let found = self.of(reason);
            if found.len() >= at_least {
                for line in &found {
                    assert_eq!(line["event"], event, "{reason} belongs to {event}");
                }
                return found;
            }
            assert!(
                Instant::now() < deadline,
                "no {event}/{reason} in the audit log; it holds: {:#?}",
                self.lines()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn scrape(&self) -> String {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", self.metrics))
            .await
            .unwrap();
        s.write_all(b"GET /metrics HTTP/1.0\r\n\r\n").await.unwrap();
        let mut text = String::new();
        s.read_to_string(&mut text).await.unwrap();
        assert!(text.starts_with("HTTP/1.0 200 OK"), "{text}");
        text
    }
}

/// Wait until the router routes. A broadcast, not the usual DM probe: this
/// hub has a manifest writer, so a DM to an unknown identity is refused.
async fn wait_broadcast_routing(url: &str, hub: &mut Child) {
    let probe = HubClient::connect(url, "probe-1").await.unwrap();
    let mut rx = probe.subscribe_channel("audit-probe").await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        assert!(
            hub.try_wait().unwrap().is_none(),
            "hub-server exited at startup"
        );
        probe
            .send(&envelope("probe-1", "audit-probe"))
            .await
            .unwrap();
        if let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await {
            return;
        }
    }
    panic!("router never started routing on {url}");
}

fn counter(text: &str, event: &str, reason: &str) -> u64 {
    let series =
        format!("nats_hub_security_events_total{{event=\"{event}\",reason=\"{reason}\"}} ");
    text.lines()
        .find_map(|l| l.strip_prefix(&series))
        .unwrap_or_else(|| panic!("{series} is not exported"))
        .parse()
        .unwrap()
}

fn gauge(text: &str, name: &str) -> u64 {
    text.lines()
        .find_map(|l| l.strip_prefix(&format!("{name} ")))
        .unwrap_or_else(|| panic!("{name} is not exported"))
        .parse()
        .unwrap()
}

fn envelope(from: &str, channel: &str) -> Envelope {
    Envelope::new(from, channel, MessageKind::Message, json!({"text": "x"}))
}

async fn api(nc: &async_nats::Client, subject: &str, op: &str, params: Value) -> Value {
    let payload = serde_json::to_vec(&json!({"op": op, "params": params})).unwrap();
    let reply = tokio::time::timeout(
        Duration::from_secs(10),
        nc.request(subject.to_string(), payload.into()),
    )
    .await
    .expect("query API reply")
    .unwrap();
    serde_json::from_slice(&reply.payload).unwrap()
}

/// HTTP status of a WS upgrade to the bridge.
async fn ws_upgrade(port: u16, query: &str, origin: Option<&str>) -> u16 {
    let mut req = format!(
        "GET /ws{query} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: Upgrade\r\n\
         Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
    );
    if let Some(origin) = origin {
        req.push_str(&format!("Origin: {origin}\r\n"));
    }
    req.push_str("\r\n");
    ws_raw(port, req.as_bytes()).await
}

/// HTTP status the bridge answers `bytes` with.
async fn ws_raw(port: u16, bytes: &[u8]) -> u16 {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    s.write_all(bytes).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    String::from_utf8_lossy(&buf[..n])
        .split_whitespace()
        .nth(1)
        .and_then(|x| x.parse().ok())
        .unwrap_or(0)
}

async fn put_record(writer: &ApiClient, identity: &str, user: &str, rev: i64) {
    writer
        .request(
            "manifest.put",
            json!({"record": {"identity": identity, "owner_kind": "user", "user": user,
                              "agent": "echo", "accept": {"from": "owner"}, "rev": rev}}),
        )
        .await
        .unwrap();
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn refusals_drops_and_presence_are_audited_and_counted() {
    let _guard = STACK_LOCK.lock().await;
    let Some(mut hub) = Hub::guarded().await else {
        eprintln!("skipping: nats-server binary not found");
        return;
    };
    let nc = async_nats::connect(&hub.url).await.unwrap();
    let before = hub.scrape().await;
    // Every reason is exported before anything happened.
    assert_eq!(counter(&before, "message_dropped", "oversize"), 0);
    assert_eq!(counter(&before, "agent_left", "presence_timeout"), 0);

    // ── authentication failures ────────────────────────────────
    // A send on the legacy self-asserted subject, on a bound-identity hub.
    nc.publish(
        "hub.send.chat",
        envelope("mallory", "chat").to_json_bytes().unwrap().into(),
    )
    .await
    .unwrap();
    let legacy = hub.expect("auth_failure", "legacy_subject", 1).await;
    assert_eq!(legacy[0]["subject"], "hub.send.chat");
    assert_eq!(legacy[0]["outcome"], "denied");
    assert_eq!(legacy[0]["tenant"], "T_AUDIT");
    assert_eq!(legacy[0]["component"], "hub-server");

    let resp = api(&nc, "hub.api.ping", "ping", json!({})).await;
    assert!(resp["error"]
        .as_str()
        .unwrap()
        .contains("legacy hub.api.<op> rejected"));
    hub.expect("auth_failure", "legacy_api_subject", 1).await;

    let resp = api(&nc, "hub.api.bad!id.ping", "ping", json!({})).await;
    assert!(resp["error"].as_str().unwrap().contains("invalid identity"));
    hub.expect("auth_failure", "invalid_api_identity", 1).await;

    assert_eq!(ws_upgrade(hub.ws, "?token=wrong-guess", None).await, 401);
    assert_eq!(ws_upgrade(hub.ws, "", None).await, 401);
    let ws = hub.expect("auth_failure", "ws_token", 2).await;
    assert_eq!(ws[0]["client_ip"], "127.0.0.1");
    let good = format!("?token={WS_TOKEN}");
    assert_eq!(
        ws_upgrade(hub.ws, &good, Some("http://evil.example")).await,
        403
    );
    let origin = hub.expect("auth_failure", "ws_origin", 1).await;
    assert_eq!(origin[0]["detail"], "http://evil.example");

    // A request that starts with a blank line is refused as it arrives.
    assert_eq!(ws_raw(hub.ws, b"\r\n\r\nGET /ws HTTP/1.1\r\n").await, 400);
    let handshake = hub.expect("rate_limited", "ws_handshake", 1).await;
    assert_eq!(handshake[0]["detail"], "malformed");
    assert_eq!(handshake[0]["client_ip"], "127.0.0.1");
    assert_eq!(handshake[0]["outcome"], "denied");

    // ── dropped messages ───────────────────────────────────────
    nc.publish("hub.pub.alice.chat", "not json at all".into())
        .await
        .unwrap();
    let undecodable = hub.expect("message_dropped", "undecodable", 1).await;
    assert_eq!(undecodable[0]["outcome"], "dropped");

    let mut bad_id = envelope("alice", "chat");
    bad_id.meta.id = "bad id\r\n".into();
    nc.publish("hub.pub.alice.chat", bad_id.to_json_bytes().unwrap().into())
        .await
        .unwrap();
    hub.expect("message_dropped", "invalid_message_id", 1).await;

    nc.publish(
        "hub.pub.bad!id.chat",
        envelope("x", "chat").to_json_bytes().unwrap().into(),
    )
    .await
    .unwrap();
    hub.expect("message_dropped", "invalid_identity", 1).await;

    let to_nobody = envelope("alice", "chat").to("not valid!");
    nc.publish(
        "hub.pub.alice.chat",
        to_nobody.to_json_bytes().unwrap().into(),
    )
    .await
    .unwrap();
    let recipient = hub.expect("message_dropped", "invalid_recipient", 1).await;
    assert_eq!(recipient[0]["identity"], "alice");
    assert_eq!(recipient[0]["target"], "not valid!");

    // Just under the NATS payload limit as sent; over it once the router
    // has stamped `meta.origin`.
    let limit = nc.server_info().max_payload;
    let mut big = envelope("alice", "chat");
    let room = limit - big.to_json_bytes().unwrap().len() - 16;
    big.payload = json!({"text": "x".repeat(room)});
    let raw = big.to_json_bytes().unwrap();
    assert!(raw.len() <= limit);
    nc.publish("hub.pub.alice.chat", raw.into()).await.unwrap();
    let oversize = hub.expect("message_dropped", "oversize", 1).await;
    assert_eq!(oversize[0]["message_id"], big.meta.id.as_str());

    // ── ACL denials ────────────────────────────────────────────
    let resp = api(
        &nc,
        "hub.api.mallory.backup.export",
        "backup.export",
        json!({"name": "x.surql"}),
    )
    .await;
    assert!(resp["error"].as_str().unwrap().starts_with("forbidden"));
    let write = hub.expect("acl_denied", "api_write_forbidden", 1).await;
    assert_eq!(write[0]["identity"], "mallory");
    assert_eq!(write[0]["op"], "backup.export");

    let resp = api(
        &nc,
        "hub.api.mallory.thread.pending",
        "thread.pending",
        json!({"identity": "alice"}),
    )
    .await;
    assert!(resp["error"].as_str().unwrap().starts_with("forbidden"));
    hub.expect("acl_denied", "api_not_visible", 1).await;

    let resp = api(
        &nc,
        "hub.api.mallory.manifest.list",
        "manifest.list",
        json!({}),
    )
    .await;
    assert!(resp["error"].as_str().unwrap().starts_with("forbidden"));
    let manifest = hub.expect("acl_denied", "manifest_forbidden", 1).await;
    assert_eq!(manifest[0]["op"], "manifest.list");

    // The accept policy: bob may not task alice's worker; "ghost" is unknown.
    let writer = ApiClient::connect_with_identity(&hub.url, "writer-1")
        .await
        .unwrap();
    put_record(&writer, "bob", "bob", 1).await;
    put_record(&writer, "alice-w", "alice", 2).await;
    let bob = HubClient::connect(&hub.url, "bob").await.unwrap();
    bob.send(&envelope("bob", "chat").to("alice-w"))
        .await
        .unwrap();
    let refused = hub.expect("acl_denied", "accept_policy", 1).await;
    assert_eq!(refused[0]["identity"], "bob");
    assert_eq!(refused[0]["target"], "alice-w");
    bob.send(&envelope("bob", "chat").to("ghost"))
        .await
        .unwrap();
    hub.expect("acl_denied", "unknown_target", 1).await;

    // ── rate limit: stored-reply lookups, 20 per sender ────────
    for _ in 0..60 {
        let mut reply = envelope("bob", "chat").to("alice-w");
        reply.meta.reply_to = Some(uuid::Uuid::new_v4().to_string());
        bob.send(&reply).await.unwrap();
    }
    let limited = hub.expect("rate_limited", "reply_lookup", 1).await;
    assert_eq!(limited[0]["identity"], "bob");

    // ── presence ───────────────────────────────────────────────
    let agent = HubClient::connect(&hub.url, "agent-x").await.unwrap();
    agent.register(vec!["worker".into()]).await.unwrap();
    let joined = hub.expect("agent_joined", "registered", 1).await;
    assert_eq!(joined[0]["identity"], "agent-x");
    assert_eq!(joined[0]["outcome"], "info");
    agent.register(vec!["worker".into()]).await.unwrap(); // already online: no event
    assert_eq!(gauge(&hub.scrape().await, "nats_hub_agents_online"), 1);
    // Silent for longer than the 1 s liveness TTL.
    let left = hub.expect("agent_left", "presence_timeout", 1).await;
    assert_eq!(left[0]["identity"], "agent-x");
    assert_eq!(gauge(&hub.scrape().await, "nats_hub_agents_online"), 0);
    agent.heartbeat().await.unwrap();
    let back = hub.expect("agent_joined", "heartbeat", 1).await;
    assert_eq!(back[0]["identity"], "agent-x");
    assert_eq!(hub.of("registered").len(), 1);

    // ── the counters agree with the log ────────────────────────
    let text = hub.scrape().await;
    for (event, reason, exactly) in [
        ("auth_failure", "legacy_subject", Some(1)),
        ("auth_failure", "legacy_api_subject", Some(1)),
        ("auth_failure", "invalid_api_identity", Some(1)),
        ("auth_failure", "ws_token", Some(2)),
        ("auth_failure", "ws_origin", Some(1)),
        ("message_dropped", "undecodable", Some(1)),
        ("message_dropped", "invalid_message_id", Some(1)),
        ("message_dropped", "invalid_identity", Some(1)),
        ("message_dropped", "invalid_recipient", Some(1)),
        ("message_dropped", "oversize", Some(1)),
        ("acl_denied", "api_write_forbidden", Some(1)),
        ("acl_denied", "api_not_visible", Some(1)),
        ("acl_denied", "manifest_forbidden", Some(1)),
        ("acl_denied", "unknown_target", Some(1)),
        ("acl_denied", "accept_policy", Some(61)), // the first DM and all 60 replies
        ("rate_limited", "reply_lookup", None),    // depends on the bucket's refill
        ("rate_limited", "ws_handshake", Some(1)),
        ("agent_joined", "registered", Some(1)),
        ("agent_joined", "heartbeat", Some(1)),
        ("agent_left", "presence_timeout", Some(1)),
    ] {
        let n = counter(&text, event, reason);
        match exactly {
            Some(want) => assert_eq!(n, want, "{event}/{reason}"),
            None => assert!((1..=60).contains(&n), "{event}/{reason} = {n}"),
        }
        // Counters are exact; lines may be fewer (flood limit), never more.
        let written = hub.of(reason).len() as u64;
        assert!(
            written >= 1 && written <= n,
            "{event}/{reason}: {written} lines, counter {n}"
        );
    }
    // The older counters still move with the new ones.
    assert!(
        text.contains("nats_hub_router_accept_refused_total 62\n"),
        "{text}"
    );
    assert!(text.contains("nats_hub_router_oversize_dropped_total 1\n"));
    assert!(text.contains("nats_hub_router_invalid_message_id_total 1\n"));
    assert!(text.contains("nats_hub_audit_dropped_total 0\n"));

    // ── what the log never holds ───────────────────────────────
    let raw = std::fs::read_to_string(&hub.audit).unwrap();
    assert!(!raw.contains(WS_TOKEN) && !raw.contains("wrong-guess"));
    assert!(
        !raw.contains(&"x".repeat(64)),
        "no payload in the audit log"
    );
    #[cfg(unix)]
    assert_eq!(mode(&hub.audit), 0o600);

    // A graceful stop flushes the log: nothing is lost at the end.
    let lines_before_stop = hub.lines().len();
    #[cfg(unix)]
    {
        // SAFETY: signals our own child process.
        unsafe { libc_kill(hub.hub.id().unwrap() as i32) };
        let status = tokio::time::timeout(Duration::from_secs(15), hub.hub.wait())
            .await
            .expect("hub-server stops on SIGTERM")
            .unwrap();
        assert!(status.success(), "{status:?}");
    }
    assert!(hub.lines().len() >= lines_before_stop);
}

#[cfg(unix)]
unsafe fn libc_kill(pid: i32) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    assert_eq!(kill(pid, 15), 0);
}

#[tokio::test]
async fn a_replayed_stream_message_is_dropped_and_audited() {
    let _guard = STACK_LOCK.lock().await;
    let Some(hub) = Hub::durable().await else {
        eprintln!("skipping: nats-server binary not found");
        return;
    };
    // Something stored on a task channel…
    let alice = HubClient::connect(&hub.url, "alice").await.unwrap();
    let watcher = HubClient::connect(&hub.url, "watcher").await.unwrap();
    let mut seen = watcher.subscribe_channel("task.replay1").await.unwrap();
    alice
        .send_message("task.replay1", json!({"status": "done"}))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), seen.recv())
        .await
        .expect("the original is routed")
        .unwrap();

    // …read back with the reply aimed at bob's ingress subject, so the
    // stored message arrives at the router as if bob had just sent it.
    let raw = async_nats::connect(&hub.url).await.unwrap();
    let req = json!({"seq": 1, "next_by_subj": "channel.task.replay1"});
    raw.publish_with_reply(
        "$JS.API.DIRECT.GET.HUB_TASKS",
        "hub.pub.bob.task.replay1",
        serde_json::to_vec(&req).unwrap().into(),
    )
    .await
    .unwrap();
    raw.flush().await.unwrap();

    let replay = hub.expect("message_dropped", "replay", 1).await;
    assert_eq!(replay[0]["subject"], "hub.pub.bob.task.replay1");
    assert!(replay[0]["detail"].as_str().unwrap().contains("JetStream"));
    assert!(
        tokio::time::timeout(Duration::from_millis(500), seen.recv())
            .await
            .is_err(),
        "the replay must not be routed"
    );
    assert_eq!(counter(&hub.scrape().await, "message_dropped", "replay"), 1);
}

/// When the accept policy refuses the orchestrator's `session_start`, the
/// router posts a terminal notice on the wave task channel from `hub-server`
/// as well as the one to the orchestrator's inbox. That is the refusal
/// reaching the orchestrator, not somebody spoofing the worker: no
/// `foreign_sender` alert may name `hub-server` (review finding A-1).
#[tokio::test]
async fn a_refused_wave_dispatch_is_not_reported_as_spoofing() {
    let _guard = STACK_LOCK.lock().await;
    let Some(hub) = Hub::guarded().await else {
        eprintln!("skipping: nats-server binary not found");
        return;
    };
    // Waves dispatch on behalf of their creator, lead-1: lead's own worker
    // takes tasks, alice's worker (owner only) refuses them.
    let writer = ApiClient::connect_with_identity(&hub.url, "writer-1")
        .await
        .unwrap();
    put_record(&writer, "lead-1", "lead", 1).await;
    put_record(&writer, "lead-w", "lead", 2).await;
    put_record(&writer, "alice-w", "alice", 3).await;
    let lead = ApiClient::connect_with_identity(&hub.url, "lead-1")
        .await
        .unwrap();
    let spawn = |wave: &'static str, worker: &'static str| {
        let lead = &lead;
        async move {
            let task = json!({"task_id": "t1", "worker": worker, "goal": "g",
                              "write_scope": ["src/t1"], "dependencies": []});
            lead.request(
                "wave.create",
                json!({"wave": {"wave_id": wave, "goal": "g", "status": "pending",
                                "orchestrator": "lead-1", "metadata": {},
                                "created_at": chrono::Utc::now().to_rfc3339()},
                       "tasks": [task]}),
            )
            .await
            .expect("wave.create");
            lead.request("wave.spawn", json!({"wave_id": wave, "timeout_secs": 60}))
                .await
                .expect("wave.spawn");
        }
    };
    let t1_reaches = |wave: &'static str, want: &'static str| {
        let lead = &lead;
        async move {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let snap = lead
                    .request("wave.status", json!({"wave_id": wave}))
                    .await
                    .expect("wave.status");
                if snap["tasks"][0]["status"] == want {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "t1 of {wave} never {want}: {snap}"
                );
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }
    };

    // The real thing: the task fails and the refusal is audited once.
    spawn("w-refused", "alice-w").await;
    let refused = hub.expect("acl_denied", "accept_policy", 1).await;
    assert_eq!(refused[0]["identity"], "hub-orchestrator");
    assert_eq!(refused[0]["target"], "alice-w");
    t1_reaches("w-refused", "failed").await;

    // Which of the two notices the orchestrator reads first is a race, and
    // the alert only fired when the task-channel copy came first. So post
    // that copy, as the router does, on a wave whose task is running.
    spawn("w-live", "lead-w").await;
    t1_reaches("w-live", "running").await;
    let raw = async_nats::connect(&hub.url).await.unwrap();
    let notice = |from: &str| {
        let mut env = Envelope::new(
            from,
            "wave.w-live.task.t1",
            MessageKind::Message,
            json!({"message_id": "dispatch-1", "refused_sender": "hub-orchestrator",
                   "status": "error", "task_id": "w-live--t1", "result": null,
                   "error": "lead-w does not accept tasks from hub-orchestrator",
                   "rejected": true}),
        );
        env.meta.id = format!("rej-term:hub-orchestrator:{from}");
        env.to_json_bytes().unwrap()
    };
    raw.publish(
        "hub.pub.hub-server.wave.w-live.task.t1",
        notice("hub-server").into(),
    )
    .await
    .unwrap();
    // The same notice from anybody else is still somebody else's message.
    raw.publish(
        "hub.pub.mallory.wave.w-live.task.t1",
        notice("mallory").into(),
    )
    .await
    .unwrap();
    raw.flush().await.unwrap();
    hub.expect("acl_denied", "foreign_sender", 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await; // room for a stray second line
    let foreign = hub.of("foreign_sender");
    assert_eq!(foreign.len(), 1, "{foreign:?}");
    assert_eq!(foreign[0]["identity"], "mallory");
    assert_eq!(foreign[0]["target"], "lead-w");
    t1_reaches("w-live", "running").await; // neither notice ended the task
    assert_eq!(hub.of("accept_policy").len(), 1);
}
