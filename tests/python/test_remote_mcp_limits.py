"""Remote MCP endpoint: token buckets, stream caps, audit lines and metrics.

Unit level, no HTTP app. The request path is test_remote_mcp_abuse.py and
the real-server flood is test_remote_mcp_flood.py.
"""
import asyncio
import json
import logging
import os
import stat

import pytest

import mcp_remote  # noqa: F401  (puts mcp_server/ on sys.path)
from mcp_remote import audit as audit_mod
from mcp_remote.audit import CATALOG, AuditLog, redact
from mcp_remote.limits import Limits, RateLimiter, StreamGate, client_ip, retry_after
from mcp_remote.metrics import Metrics, parse_addr, serve_metrics


class Clock:
    def __init__(self):
        self.now = 1000.0

    def __call__(self):
        return self.now


def test_bucket_allows_the_burst_then_refills_at_the_rate():
    clock = Clock()
    limiter = RateLimiter(rate=2.0, burst=5, clock=clock)
    assert [limiter.take("a") for _ in range(5)] == [0.0] * 5
    assert limiter.take("a") == pytest.approx(0.5)  # one token at 2/s
    clock.now += 0.25
    assert limiter.take("a") == pytest.approx(0.25)  # refusals don't cost tokens
    clock.now += 0.25
    assert limiter.take("a") == 0.0
    clock.now += 60  # a long idle period refills to the burst, never beyond
    assert [limiter.take("a") for _ in range(6)].count(0.0) == 5


def test_buckets_are_independent_per_caller():
    clock = Clock()
    limiter = RateLimiter(rate=1.0, burst=3, clock=clock)
    assert [limiter.take("abuser") for _ in range(10)].count(0.0) == 3
    assert all(limiter.take(f"legit-{i}") == 0.0 for i in range(50))
    assert limiter.take("abuser") > 0


def test_a_disabled_limiter_never_refuses_and_tracks_nothing():
    limiter = RateLimiter(rate=0, burst=0)
    assert not limiter.enabled
    assert all(limiter.take("x") == 0.0 for _ in range(1000))
    assert len(limiter) == 0


def test_tracked_callers_are_bounded_and_the_oldest_is_forgotten():
    clock = Clock()
    limiter = RateLimiter(rate=1.0, burst=1, max_keys=3, clock=clock)
    for key in ("a", "b", "c"):
        assert limiter.take(key) == 0.0
    assert limiter.take("a") > 0  # "a" is spent, and now the most recently seen
    assert limiter.take("d") == 0.0  # evicts "b", the least recently seen
    assert len(limiter) == 3
    assert limiter.take("a") > 0  # still tracked, still spent
    assert limiter.take("b") == 0.0  # forgotten, so it starts full again
    assert len(limiter) == 3


def test_retry_after_is_whole_seconds_and_never_zero():
    assert retry_after(0.001) == 1
    assert retry_after(1.0) == 1
    assert retry_after(1.01) == 2
    assert retry_after(59.2) == 60


def test_stream_gate_caps_per_caller_and_in_total():
    gate = StreamGate(total=3)
    assert gate.enter("a", 2) is None and gate.enter("a", 2) is None
    assert gate.enter("a", 2) == "caller"
    assert gate.enter("b", 2) is None
    assert gate.active == 3
    assert gate.enter("c", 2) == "total"  # the process is full
    assert gate.enter("a", 2) == "caller"  # a caller over its own cap is told so
    gate.leave("a")
    assert gate.held("a") == 1 and gate.active == 2
    assert gate.enter("c", 2) is None
    for key in ("a", "b", "c"):
        gate.leave(key)
    gate.leave("never-entered")
    assert gate.active == 0 and gate.held("a") == 0
    unlimited = StreamGate(total=0)
    assert all(unlimited.enter("x", 0) is None for _ in range(100))


@pytest.mark.parametrize("host,key", [
    ("203.0.113.7", "203.0.113.7"),
    ("::ffff:203.0.113.7", "203.0.113.7"),
    ("2001:db8:1:2:aaaa:bbbb:cccc:dddd", "2001:db8:1:2::/64"),
    ("2001:db8:1:2::1", "2001:db8:1:2::/64"),
    ("fe80::1%eth0", "fe80::/64"),
    (None, "unknown"), ("", "unknown"), ("not-an-ip", "unknown"),
])
def test_client_ip_keys(host, key):
    assert client_ip(host) == key


def test_limits_validation_and_env():
    assert Limits().identity_rate > 0 and Limits().ip_rate > 0
    limits = Limits.from_env({"MCP_REMOTE_IDENTITY_RATE": "2.5", "MCP_REMOTE_IDENTITY_BURST": "7",
                              "MCP_REMOTE_TOTAL_STREAMS": "0", "UNRELATED": "x"})
    assert (limits.identity_rate, limits.identity_burst, limits.total_streams) == (2.5, 7, 0)
    assert limits.ip_rate == Limits().ip_rate
    slow = Limits.from_env({"MCP_REMOTE_ANON_STREAMS": "5", "MCP_REMOTE_WRITE_TIMEOUT_SECS": "2.5"})
    assert (slow.anon_streams, slow.write_timeout_secs) == (5, 2.5)
    assert (Limits().anon_streams, Limits().write_timeout_secs) == (64, 30.0)
    for bad in ({"identity_rate": -1}, {"identity_rate": float("nan")},
                {"identity_rate": 1, "identity_burst": 0}, {"max_body_bytes": -5},
                {"max_keys": 0}, {"write_timeout_secs": float("inf")}, {"anon_streams": -1}):
        with pytest.raises(ValueError):
            Limits(**bad)
    with pytest.raises(ValueError, match="MCP_REMOTE_IP_RATE"):
        Limits.from_env({"MCP_REMOTE_IP_RATE": "fast"})


def _lines(caplog):
    return [json.loads(r.getMessage()) for r in caplog.records if r.name == audit_mod.LOGGER_NAME]


def test_audit_line_schema_and_counter(caplog):
    metrics = Metrics()
    log = AuditLog(metrics)
    with caplog.at_level(logging.INFO, logger=audit_mod.LOGGER_NAME):
        log.emit("rate_limited", "identity_rate", identity="claude-web-1", tenant="T_A",
                 client_ip="203.0.113.7", method="POST", path="/mcp", status=429,
                 retry_after=2, limit=10.0)
    (line,) = _lines(caplog)
    assert line["audit"] == 1 and line["component"] == "mcp-remote"
    assert (line["event"], line["reason"], line["outcome"]) == (
        "rate_limited", "identity_rate", "denied")
    assert line["identity"] == "claude-web-1" and line["status"] == 429
    assert line["ts"].endswith("Z") and "T" in line["ts"]
    assert "tool" not in line and "detail" not in line  # unset fields are left out
    assert metrics.security_events[("rate_limited", "identity_rate")] == 1


def test_audit_reasons_are_a_closed_set(caplog):
    metrics = Metrics()
    log = AuditLog(metrics)
    with caplog.at_level(logging.INFO, logger=audit_mod.LOGGER_NAME):
        log.emit("rate_limited", "made-up-reason")
        log.emit("made-up-event", "x")
    assert [(e["event"], e["reason"]) for e in _lines(caplog)] == [
        ("rate_limited", "other"), ("other", "other")]
    assert set(metrics.security_events) == {("rate_limited", "other"), ("other", "other")}
    with pytest.raises(TypeError):  # no free-form fields: the keywords are fixed
        log.emit("rate_limited", "ip_rate", token="x")


JWT = "eyJhbGciOiJFZERTQSJ9.eyJzdWIiOiJ1In0.c2lnbmF0dXJlLXNpZ25hdHVyZQ"
SEED = "SUAGZNV5TUB2QH5OBXLGSA5EMAMIKA5GPI7OQB5UPGJ4ZCP7YVBU7AURQY"


def test_audit_never_writes_a_credential(caplog):
    log = AuditLog(Metrics())
    with caplog.at_level(logging.INFO, logger=audit_mod.LOGGER_NAME):
        log.emit("acl_denied", "credentials_refused", identity=JWT, kid=JWT,
                 detail=f"refused Bearer {JWT} seed {SEED}", path=f"/mcp/{JWT}",
                 client_id="x" * 5000)
    raw = caplog.records[-1].getMessage()
    assert JWT not in raw and SEED not in raw and "c2lnbmF0dXJl" not in raw
    line = json.loads(raw)
    assert line["identity"] == "[REDACTED]" and "[REDACTED]" in line["detail"]
    assert len(line["client_id"]) == 256  # long values are cut
    assert redact("plain text, an id abc-123 and hub.pub.me.task") == (
        "plain text, an id abc-123 and hub.pub.me.task")
    assert "\n" not in raw  # one event, one line, whatever the values hold
    with caplog.at_level(logging.INFO, logger=audit_mod.LOGGER_NAME):
        log.emit("auth_failure", "unknown_key", kid='k"\n{"audit":1,"event":"forged"}')
    forged = caplog.records[-1].getMessage()
    assert "\n" not in forged and json.loads(forged)["event"] == "auth_failure"


def test_audit_lines_are_flood_limited_but_every_event_is_counted(caplog):
    clock, metrics = Clock(), Metrics()
    log = AuditLog(metrics, lines_per_sec=1.0, burst=3, clock=clock)
    with caplog.at_level(logging.INFO, logger=audit_mod.LOGGER_NAME):
        for _ in range(10):
            log.emit("rate_limited", "ip_rate", client_ip="203.0.113.7")
        log.emit("auth_failure", "expired")  # another event has its own budget
        clock.now += 1.0
        log.emit("rate_limited", "ip_rate", client_ip="203.0.113.7")
    lines = _lines(caplog)
    limited = [e for e in lines if e["event"] == "rate_limited"]
    assert len(limited) == 4 and len(lines) == 5
    assert limited[-1]["suppressed"] == 7 and "suppressed" not in limited[0]
    assert metrics.security_events[("rate_limited", "ip_rate")] == 11
    assert metrics.audit_suppressed == 7


@pytest.mark.parametrize("mask", [0o022, 0o077, 0o000])
def test_audit_file_is_private_whatever_the_umask(tmp_path, mask):
    path = tmp_path / "audit.jsonl"
    old = os.umask(mask)
    try:
        audit_mod.configure_sink(str(path))
        AuditLog(Metrics()).emit("agent_joined", "connected", identity="me", tenant="T_A")
    finally:
        audit_mod.close_sink()  # flushes the writer thread
        os.umask(old)
        log = logging.getLogger(audit_mod.LOGGER_NAME)
        for handler in list(log.handlers):
            log.removeHandler(handler)
        log.propagate = True
    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    (line,) = path.read_text().splitlines()
    assert json.loads(line)["event"] == "agent_joined"  # bare JSON, no log prefix


def test_metrics_render_every_catalogued_pair_and_only_bounded_labels():
    metrics = Metrics(tools=("whoami", "delegate"))
    metrics.requests[200] += 3
    metrics.requests[429] += 2
    metrics.security_events[("rate_limited", "identity_rate")] += 2
    metrics.tool_call("whoami", True)
    metrics.tool_call('evil"\n} 1', False)  # a caller-chosen name is not a label
    metrics.gauge("mcp_remote_active_streams", "In flight.", lambda: 4)
    metrics.gauge("mcp_remote_broken", "Raises.", lambda: 1 / 0)
    text = metrics.render()
    assert 'mcp_remote_http_requests_total{code="429"} 2' in text
    assert 'mcp_remote_security_events_total{event="rate_limited",reason="identity_rate"} 2' in text
    for event, reasons in CATALOG.items():
        for reason in reasons:
            assert f'event="{event}",reason="{reason}"' in text, (event, reason)
    assert 'mcp_remote_tool_calls_total{tool="whoami",outcome="ok"} 1' in text
    assert 'mcp_remote_tool_calls_total{tool="other",outcome="error"} 1' in text
    assert "evil" not in text
    assert "mcp_remote_active_streams 4" in text and "mcp_remote_broken" not in text
    for line in text.splitlines():  # exposition format: comments or `name[{labels}] value`
        assert line.startswith("# ") or line.rsplit(" ", 1)[1].replace(".", "").isdigit(), line


def test_metrics_addr_parsing():
    assert parse_addr("127.0.0.1:9401") == ("127.0.0.1", 9401)
    assert parse_addr("[::1]:9401") == ("::1", 9401)
    for bad in ("9401", "host:", ":9401", "host:http", "host:99999"):
        with pytest.raises(ValueError):
            parse_addr(bad)


def test_metrics_listener_serves_only_get_metrics_and_drops_silent_clients(monkeypatch):
    from mcp_remote import metrics as metrics_mod
    monkeypatch.setattr(metrics_mod, "READ_TIMEOUT", 0.2)

    async def ask(port, request):
        reader, writer = await asyncio.open_connection("127.0.0.1", port)
        writer.write(request)
        await writer.drain()
        data = await asyncio.wait_for(reader.read(), 5)
        writer.close()
        return data.decode()

    async def go():
        metrics = Metrics()
        metrics.requests[200] += 1
        server = await serve_metrics("127.0.0.1:0", metrics)
        port = server.sockets[0].getsockname()[1]
        try:
            ok = await ask(port, b"GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n")
            assert ok.startswith("HTTP/1.1 200 OK") and "text/plain; version=0.0.4" in ok
            assert 'mcp_remote_http_requests_total{code="200"} 1' in ok
            assert (await ask(port, b"GET / HTTP/1.1\r\n\r\n")).startswith("HTTP/1.1 404")
            post = await ask(port, b"POST /metrics HTTP/1.1\r\n\r\n")
            assert post.startswith("HTTP/1.1 405") and "Allow: GET, HEAD" in post
            assert (await ask(port, b"\r\n")).startswith("HTTP/1.1 400")
            assert await ask(port, b"") == ""  # says nothing: cut off, no response
            assert await ask(port, b"GET /" + b"a" * 20_000) == ""  # endless request line
            again = await ask(port, b"GET /metrics HTTP/1.1\r\n\r\n")
            assert again.startswith("HTTP/1.1 200 OK")  # still serving afterwards
        finally:
            server.close()
            await server.wait_closed()
    asyncio.run(go())
