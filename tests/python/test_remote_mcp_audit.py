"""Remote MCP endpoint: what reaches the audit log and the counters, and what
never does (tokens, the service key). In process; see test_remote_mcp_abuse.py
for the limits themselves.
"""
import asyncio
import json
import logging
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import jwt
import pytest

from remote_mcp_app import (ACCEPT, ISSUER, RESOURCE, SERVICE_KEY, audit_lines, call, client,
                            make_app, mint, tool_result)
from mcp_remote.audit import CATALOG
from mcp_remote.pool import NatsPool
from stub_control_plane.tokens import TokenIssuer


def _raw(issuer, **claims):
    now = int(time.time())
    body = {"iss": ISSUER, "sub": "u", "aud": RESOURCE, "iat": now, "exp": now + 60,
            "scope": "acs:hub", "jti": "j", "acs_tenant": "T_A", "acs_identity": "me-1"}
    body.update(claims)
    body = {k: v for k, v in body.items() if v is not None}
    return jwt.encode(body, issuer._key, algorithm="EdDSA", headers={"kid": issuer.kid})


def _bad_tokens(issuer):
    """reason → Authorization header value that must be refused for it."""
    stranger = TokenIssuer(ISSUER)  # same issuer URL, a key the endpoint doesn't know
    good = mint(issuer)
    head, payload, sig = good.split(".")
    return {
        "missing_token": None,
        "malformed_header": "Basic dXNlcjpwYXNz",
        "malformed_token": "Bearer not-a-jwt",
        "unknown_key": f"Bearer {mint(stranger)}",
        "invalid_signature": f"Bearer {head}.{payload}.{sig[:-8]}AAAAAAAA",
        "expired": f"Bearer {mint(issuer, ttl_secs=-60)}",
        "not_yet_valid": f"Bearer {_raw(issuer, iat=int(time.time()) + 3600)}",
        "wrong_audience": f"Bearer {mint(issuer, audience='http://other.test/mcp')}",
        "wrong_issuer": f"Bearer {_raw(issuer, iss='http://evil.test')}",
        "invalid_claims": f"Bearer {_raw(issuer, acs_identity=None)}",
        "invalid_identity": f"Bearer {mint(issuer, identity='a.b')}",
        "insufficient_scope": f"Bearer {mint(issuer, scopes=['other'])}",
    }


def test_every_auth_failure_is_audited_with_its_reason_and_the_client_learns_nothing():
    async def go():
        app, issuer = make_app()
        cases = _bad_tokens(issuer)
        # Every reason the endpoint can give is covered, except the SDK's own
        # generic refusal of a token our verifier accepted.
        assert set(cases) == set(CATALOG["auth_failure"]) - {"rejected"}
        async with app.router.lifespan_context(app), audit_lines() as audit:
            for n, (reason, header) in enumerate(cases.items()):
                headers = {**ACCEPT, **({"Authorization": header} if header else {})}
                async with client(app, ip=f"198.51.100.{n + 1}") as http:
                    resp = await http.post("/mcp", json=call(), headers=headers)
                www = resp.headers["www-authenticate"]
                assert www.startswith("Bearer ") and "resource_metadata=" in www
                if reason == "insufficient_scope":  # RFC 6750's own, distinct answer
                    assert resp.status_code == 403 and 'error="insufficient_scope"' in www
                else:
                    # Why a token was refused stays in the audit log: every
                    # 401 is the same generic invalid_token.
                    assert resp.status_code == 401, (reason, resp.status_code)
                    assert 'error="invalid_token"' in www
                    assert reason not in resp.text and reason not in www
                lines = audit.of("auth_failure", reason)
                assert len(lines) == 1, (reason, audit.events)
                assert lines[0]["client_ip"] == f"198.51.100.{n + 1}"
                assert lines[0]["outcome"] == "denied" and lines[0]["path"] == "/mcp"
                assert app.state.metrics.security_events[("auth_failure", reason)] == 1
            (unknown,) = audit.of("auth_failure", "unknown_key")
            assert len(unknown["kid"]) == 16  # which key it named, for rotation problems
            # A good token is no event at all.
            before = len(audit.events)
            async with client(app, mint(issuer)) as http:
                assert (await http.post("/mcp", json=call(), headers=ACCEPT)).status_code == 200
            assert len(audit.events) == before
    asyncio.run(go())


def test_a_refused_token_is_counted_even_when_the_request_is_rate_limited():
    async def go():
        app, issuer = make_app(ip_rate=1, ip_burst=2)
        forged = f"Bearer {mint(TokenIssuer(ISSUER))}"
        async with app.router.lifespan_context(app), audit_lines() as audit, client(app) as http:
            codes = [(await http.post("/mcp", json=call(),
                                      headers={**ACCEPT, "Authorization": forged})).status_code
                     for _ in range(10)]
        assert codes == [401, 401] + [429] * 8
        events = app.state.metrics.security_events
        assert events[("auth_failure", "unknown_key")] == 10  # every attempt
        assert events[("rate_limited", "ip_rate")] == 8
        assert len(audit.of("auth_failure")) == 10 and len(audit.of("rate_limited")) == 8
    asyncio.run(go())


def test_no_token_or_key_reaches_any_log(caplog):
    async def go():
        app, issuer = make_app(identity_rate=1, identity_burst=6, ip_rate=1, ip_burst=6,
                               max_body_bytes=4096)
        good, expired = mint(issuer, "leak-check-1"), mint(issuer, ttl_secs=-60)
        forged = mint(TokenIssuer(ISSUER))
        secrets = [good, expired, forged, SERVICE_KEY]
        bodies = []
        async with app.router.lifespan_context(app), audit_lines() as audit:
            for token in (good, expired, forged, None):
                async with client(app, token) as http:
                    for _ in range(3):
                        bodies.append(await http.post("/mcp", json=call(), headers=ACCEPT))
                    bodies.append(await http.post(
                        "/mcp", json=call(args={"pad": "x" * 9000}), headers=ACCEPT))
                    bodies.append(await http.post(
                        "/mcp", json=call("send_direct", {"to": "bob", "message": "m",
                                                          "from": "someone-else"}),
                        headers=ACCEPT))
                    for _ in range(4):  # through the rest of the burst into 429s
                        bodies.append(await http.post("/mcp", json=call(), headers=ACCEPT))
            # A bus tool: the endpoint sends the token and the service key to
            # the (unreachable) control plane and reports the failure.
            async with client(app, mint(issuer, "leak-check-2")) as http:
                err, out = tool_result(await http.post(
                    "/mcp", json=call("list_agents"), headers=ACCEPT))
            assert err and "control plane" in out["error"]
        assert {e["event"] for e in audit.events} >= {
            "auth_failure", "rate_limited", "payload_rejected", "acl_denied"}
        return secrets, audit.raw, bodies, app.state.metrics.render()

    # Every logger, down to DEBUG: more than production ever logs (INFO, with
    # the HTTP and MCP libraries at WARNING).
    with caplog.at_level(logging.DEBUG):
        secrets, audit_raw, responses, exposition = asyncio.run(go())
    haystacks = {
        "audit log": "\n".join(audit_raw),
        "application logs": caplog.text + "\n".join(str(r.args) for r in caplog.records),
        "metrics": exposition,
    }
    for secret in secrets:
        # Not the whole credential, and not its signature or payload either.
        needles = [secret] + [part for part in secret.split(".") if len(part) > 20]
        for needle in needles:
            for where, text in haystacks.items():
                assert needle not in text, f"credential material in the {where}"
    for resp in responses:  # a refusal never echoes what was sent
        if resp.status_code in (401, 403, 413, 429):
            assert not any(secret in resp.text for secret in secrets)
            assert not any(secret in str(resp.headers) for secret in secrets)
    assert "eyJ" not in haystacks["audit log"]


def test_a_token_in_the_request_path_is_blanked_in_the_audit_line():
    async def go():
        app, issuer = make_app()
        token = mint(issuer)
        async with app.router.lifespan_context(app), audit_lines() as audit, \
                client(app) as http:
            resp = await http.post(f"/mcp/{token}", json=call(), headers=ACCEPT)
            assert resp.status_code == 404
            assert (await http.post("/mcp", json=call(), headers=ACCEPT)).status_code == 401
        assert token not in "\n".join(audit.raw) and "eyJ" not in "\n".join(audit.raw)
        assert audit.of("auth_failure", "missing_token")[0]["path"] == "/mcp"
    asyncio.run(go())


def test_acting_as_another_identity_is_audited_as_an_acl_denial():
    async def go():
        app, issuer = make_app()
        async with app.router.lifespan_context(app), audit_lines() as audit, \
                client(app, mint(issuer, "claude-web-7")) as http:
            err, out = tool_result(await http.post("/mcp", headers=ACCEPT, json=call(
                "send_direct", {"to": "bob", "message": "x", "from": "claude-web-1"})))
            assert err and "authenticated identity" in out["error"]
            err, _ = tool_result(await http.post("/mcp", headers=ACCEPT, json=call(
                "send_direct", {"to": "bob", "message": "x", "from": "claude-web-7"})))
        (line,) = audit.of("acl_denied")  # naming yourself is not an override
        assert (line["reason"], line["tool"], line["identity"], line["tenant"]) == (
            "identity_override", "send_direct", "claude-web-7", "T_A")
        metrics = app.state.metrics
        assert metrics.security_events[("acl_denied", "identity_override")] == 1
        assert metrics.tool_calls[("send_direct", "error")] == 2  # no control plane here
    asyncio.run(go())


@pytest.fixture
def refusing_control_plane():
    """A control plane that answers every credential request with 403."""
    seen = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            self.rfile.read(int(self.headers.get("Content-Length", 0)))
            seen.append(self.path)
            raw = json.dumps({"error": "access_denied",
                              "error_description": "identity revoked"}).encode()
            self.send_response(403)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    yield f"http://127.0.0.1:{server.server_port}", seen
    server.shutdown()
    server.server_close()
    thread.join(timeout=5)


def test_a_credential_refusal_by_the_control_plane_is_audited(refusing_control_plane):
    url, seen = refusing_control_plane

    async def go():
        app, issuer = make_app(cp_url=url)
        async with app.router.lifespan_context(app), audit_lines() as audit, \
                client(app, mint(issuer, "revoked-1")) as http:
            err, out = tool_result(await http.post("/mcp", json=call("list_agents"),
                                                   headers=ACCEPT))
            assert err and "refused NATS credentials" in out["error"]
        (line,) = audit.of("acl_denied", "credentials_refused")
        assert (line["identity"], line["tenant"], line["status"]) == ("revoked-1", "T_A", 403)
        assert line["detail"] == "identity revoked"
        assert not audit.of("agent_joined")  # it never got a connection
    asyncio.run(go())
    assert seen == ["/v1/credentials/nats"]


class _FakeNats:
    is_closed = False

    def __init__(self):
        self.options = {}

    async def drain(self):
        self.is_closed = True


def test_identities_joining_and_leaving_the_pool_are_audited(monkeypatch):
    async def go():
        app, _ = make_app()
        audit_log, metrics = app.state.audit, app.state.metrics
        pool = NatsPool(nats_url="nats://127.0.0.1:1", cp_url="http://127.0.0.1:1",
                        service_key=SERVICE_KEY, max_conns=2, audit=audit_log)
        callbacks = {}

        async def fake_fetch(key, entry, access_token):
            entry.jwt, entry.jwt_exp = "jwt", time.time() + 3600

        async def fake_connect(url, **kwargs):
            callbacks[kwargs["identity"]] = kwargs["error_cb"]
            return _FakeNats()

        monkeypatch.setattr(pool, "_fetch_jwt", fake_fetch)
        monkeypatch.setattr("mcp_remote.pool.nats_connect.connect_nats", fake_connect)
        monkeypatch.setattr("mcp_remote.pool.DRAIN_GRACE", 0)
        async with audit_lines() as audit:
            first = await pool.get("T_A", "web-1", "access-token")
            assert await pool.get("T_A", "web-1", "access-token") is first  # reused: no event
            await pool.get("T_A", "web-2", "access-token")
            assert [e["identity"] for e in audit.of("agent_joined")] == ["web-1", "web-2"]
            await pool.get("T_A", "web-3", "access-token")  # over max_conns: oldest goes
            assert [(e["identity"], e["reason"]) for e in audit.of("agent_left")] == [
                ("web-1", "evicted")]
            # nats-server refusing a publish of this identity is an ACL denial.
            await callbacks["web-2"](Exception(
                'nats: permissions violation for publish to "hub.pub.other.x"'))
            await callbacks["web-2"](Exception("nats: slow consumer"))
            (denied,) = audit.of("acl_denied", "nats_permission")
            assert denied["identity"] == "web-2" and "hub.pub.other.x" in denied["detail"]
            await pool.close()
            left = [(e["identity"], e["reason"]) for e in audit.of("agent_left")]
            assert sorted(left[1:]) == [("web-2", "shutdown"), ("web-3", "shutdown")]
        assert metrics.security_events[("agent_joined", "connected")] == 3
        assert metrics.security_events[("agent_left", "shutdown")] == 2
        assert all(e["outcome"] == "info" for e in audit.of("agent_joined"))
    asyncio.run(go())


def test_metrics_listener_runs_with_the_app_and_reports_the_flood():
    async def scrape(port):
        reader, writer = await asyncio.open_connection("127.0.0.1", port)
        writer.write(b"GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n")
        await writer.drain()
        data = (await reader.read()).decode()
        writer.close()
        return data

    async def go():
        app, issuer = make_app(metrics_addr="127.0.0.1:0", identity_rate=1, identity_burst=3)
        async with app.router.lifespan_context(app):
            port = app.state.metrics_server.sockets[0].getsockname()[1]
            async with client(app, mint(issuer)) as http:
                codes = [(await http.post("/mcp", json=call(), headers=ACCEPT)).status_code
                         for _ in range(8)]
            assert codes == [200] * 3 + [429] * 5
            text = await scrape(port)
        assert text.startswith("HTTP/1.1 200 OK")
        for expected in (
                'mcp_remote_http_requests_total{code="200"} 3',
                'mcp_remote_http_requests_total{code="429"} 5',
                'mcp_remote_security_events_total{event="rate_limited",reason="identity_rate"} 5',
                'mcp_remote_security_events_total{event="auth_failure",reason="expired"} 0',
                'mcp_remote_tool_calls_total{tool="whoami",outcome="ok"} 3',
                "mcp_remote_active_streams 0",
                "mcp_remote_rate_limit_identities 1",
                "mcp_remote_identity_connections 0"):
            assert expected in text, expected
        assert "claude-web-7" not in text and "198.51.100" not in text  # no per-caller series
        with pytest.raises(OSError):  # the listener stops with the app
            await scrape(port)
    asyncio.run(go())
