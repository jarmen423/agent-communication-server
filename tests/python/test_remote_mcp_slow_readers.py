"""Clients that never read what the remote MCP endpoint sends them.

Regression tests for the stream-slot lockout of the 2026-12-15 review (M-1):
a client that pipelined requests and never read the answers blocked a
response write while holding a stream slot. Anonymous clients took slots
from the same pool as signed-in users, and the write that ends a stream at
``max_stream_secs`` had no deadline, so sixteen such sockets answered every
real user ``503`` for as long as they stayed open.

The live tests run the endpoint under uvicorn on a real socket, so TCP flow
control applies: the attackers shrink their receive window and never read.
The in-process tests replace the client with an ASGI ``send`` that never
returns, which is what a write to a zero-window peer does.
"""
import asyncio
import contextlib
import json
import logging
import socket
import threading
import time

import httpx
import pytest
import uvicorn

from mcp_remote import audit as audit_mod
from remote_mcp_app import (ACCEPT, AuditCapture, audit_lines, call, client, make_app, mint,
                            tool_result)

ATTACK_IPS = ("127.0.0.2", "127.0.0.3")  # two clients: the per-IP cap is 8 each
TOOLS_LIST = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}).encode()


@contextlib.contextmanager
def serving(app):
    """``app`` under uvicorn on 127.0.0.1; yields the port."""
    sock = socket.socket()
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    # Accepted connections inherit a small send buffer, so a client that
    # stops reading blocks a write after a few tens of KiB, as it would on a
    # busy server; the test needn't push megabytes first.
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
    sock.bind(("127.0.0.1", 0))
    sock.listen(256)
    server = uvicorn.Server(uvicorn.Config(app, log_level="critical", lifespan="on",
                                           timeout_graceful_shutdown=5))
    thread = threading.Thread(target=server.run, kwargs={"sockets": [sock]}, daemon=True)
    thread.start()
    deadline = time.monotonic() + 15
    while not server.started:
        assert thread.is_alive() and time.monotonic() < deadline, "uvicorn did not start"
        time.sleep(0.02)
    try:
        yield sock.getsockname()[1]
    finally:
        server.should_exit = True
        thread.join(timeout=20)
        sock.close()


def non_reader(port, src="127.0.0.1"):
    """A connected socket that advertises the smallest receive window."""
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 1024)
    try:
        s.bind((src, 0))
    except OSError:
        s.close()
        pytest.skip(f"cannot bind {src} (needs Linux loopback addresses)")
    s.connect(("127.0.0.1", port))
    return s


def pipelined(request: bytes, count: int) -> bytes:
    return request * count


def get_mcp() -> bytes:
    return b"GET /mcp HTTP/1.1\r\nHost: mcp.test\r\nAccept: text/event-stream\r\n\r\n"


def post_mcp(token: str, body: bytes) -> bytes:
    return (b"POST /mcp HTTP/1.1\r\nHost: mcp.test\r\n"
            b"Accept: application/json, text/event-stream\r\nContent-Type: application/json\r\n"
            + f"Authorization: Bearer {token}\r\nContent-Length: {len(body)}\r\n\r\n".encode()
            + body)


@contextlib.contextmanager
def audit_capture():
    """The audit lines written while inside, from any thread."""
    capture, log = AuditCapture(), logging.getLogger(audit_mod.LOGGER_NAME)
    old_level = log.level
    log.setLevel(logging.INFO)
    log.addHandler(capture)
    try:
        yield capture
    finally:
        log.removeHandler(capture)
        log.setLevel(old_level)


def until(predicate, timeout=10.0, what="condition"):
    deadline = time.monotonic() + timeout
    while not predicate():
        assert time.monotonic() < deadline, f"{what} not reached in {timeout}s"
        time.sleep(0.02)


def legit_calls(port, issuer, count, identity=None):
    """``count`` concurrent whoami calls by signed-in users (``real-user-<n>``
    each, or all as ``identity``), each on its own connection; their status
    codes."""
    who = [identity or f"real-user-{n}" for n in range(count)]
    tokens = {i: mint(issuer, i) for i in set(who)}

    async def go():
        limits = httpx.Limits(max_connections=None, max_keepalive_connections=0)
        async with httpx.AsyncClient(base_url=f"http://127.0.0.1:{port}", limits=limits,
                                     timeout=30.0) as http:
            done = await asyncio.gather(*(http.post(
                "/mcp", json=call(), headers={**ACCEPT, "Authorization": f"Bearer {tokens[i]}"})
                for i in who))
        for ident, resp in zip(who, done):
            if resp.status_code == 200:
                assert tool_result(resp)[1]["data"]["identity"] == ident
        return [r.status_code for r in done]

    return asyncio.run(go())


def test_anonymous_clients_that_never_read_hold_no_slot():
    # The review's reproduction: 16 slots in all, 8 per client IP, and 16
    # anonymous connections from two IPs that each pipeline hundreds of
    # requests and read nothing. Before the fix each one blocked a write and
    # held its slot until max_stream_secs (600 s by default; a minute here),
    # or for good when the write that blocked was a response's first. The
    # per-IP rate limit is off only so the buffers fill fast; it bounds the
    # attack's speed, not whether it works.
    app, issuer = make_app(total_streams=16, ip_rate=0, ip_burst=0, identity_rate=0,
                           identity_burst=0, max_stream_secs=60, write_timeout_secs=1)
    guard = app.state.guard
    with serving(app) as port:
        attackers = [non_reader(port, ip) for ip in ATTACK_IPS for _ in range(8)]
        try:
            for s in attackers:
                s.sendall(pipelined(get_mcp(), 300))
            until(lambda: app.state.metrics.requests[401] >= len(attackers),
                  what="every attacker answered")
            time.sleep(1.5)  # long enough for the buffers to fill, before the fix
            # Real users get every slot the process has, while the attackers
            # are still connected. (Before the fix: sixteen 503s.)
            assert legit_calls(port, issuer, 16) == [200] * 16
            assert app.state.metrics.requests[503] == 0
            # Nothing is held: each connection got one answer and was closed
            # (Connection: close), so nothing was left to block on.
            assert guard.anon_streams.active == 0
            assert app.state.metrics.requests[401] == len(attackers)
            assert app.state.metrics.security_events[
                ("auth_failure", "missing_token")] == len(attackers)
        finally:
            for s in attackers:
                s.close()


def test_a_signed_in_client_that_stops_reading_loses_its_slots():
    # Signed-in connections are kept alive, so one can pipeline. Each
    # tools/list answer is ~15 KiB: a few fill the buffers and the next write
    # blocks. The write deadline cancels that request and frees its slot;
    # the stream deadline is far away, so it is not what frees them.
    app, issuer = make_app(total_streams=16, identity_streams=4, identity_rate=0,
                           identity_burst=0, max_stream_secs=60, write_timeout_secs=2)
    guard, key = app.state.guard, "id:T_A/slow-reader"
    token = mint(issuer, "slow-reader")
    with serving(app) as port, audit_capture() as audit:
        readers = [non_reader(port) for _ in range(4)]
        try:
            for s in readers:
                s.sendall(pipelined(post_mcp(token, TOOLS_LIST), 40))
            # The attack works: the identity's four slots are all held...
            until(lambda: guard.streams.held(key) == 4, what="all four slots taken")
            t0 = time.monotonic()
            # ...until the write deadline frees them, sockets still open.
            until(lambda: guard.streams.held(key) == 0, timeout=10, what="slots freed")
            assert time.monotonic() - t0 < 6
            closed = audit.of("stream_closed", "write_timeout")
            assert len(closed) == 4 and {e["identity"] for e in closed} == {"slow-reader"}
            assert all(e["limit"] == 2 for e in closed)
            assert app.state.metrics.security_events[("stream_closed", "write_timeout")] == 4
            # The same identity is served again, and everybody else gets
            # every slot of the process.
            assert legit_calls(port, issuer, 1, "slow-reader") == [200]
            assert legit_calls(port, issuer, 16) == [200] * 16
            # A slot is released just after its answer is written.
            until(lambda: guard.streams.active == 0, timeout=5, what="all slots free")
        finally:
            for s in readers:
                s.close()


@pytest.fixture
def held_whoami(monkeypatch):
    """whoami never answers, so a call stays in flight until it is cancelled."""
    from mcp_remote import handlers

    async def never(args):
        await asyncio.Event().wait()

    monkeypatch.setitem(handlers.HANDLERS, "whoami", never)


def stalled_send(after: int):
    """An ASGI ``send`` that takes ``after`` messages, then blocks for good:
    a peer whose receive window stays at zero."""
    sent: list[dict] = []

    async def send(message):
        if len(sent) >= after:
            await asyncio.Event().wait()
        sent.append(message)

    return send, sent


async def asgi_call(app, token, send):
    body = json.dumps(call()).encode()
    scope = {"type": "http", "asgi": {"version": "3.0"}, "http_version": "1.1",
             "method": "POST", "scheme": "http", "path": "/mcp", "raw_path": b"/mcp",
             "query_string": b"", "root_path": "", "client": ("198.51.100.7", 5000),
             "server": ("mcp.test", 80),
             "headers": [(b"host", b"mcp.test"), (b"authorization", f"Bearer {token}".encode()),
                         (b"accept", ACCEPT["Accept"].encode()),
                         (b"content-type", b"application/json"),
                         (b"content-length", str(len(body)).encode())]}
    messages = [{"type": "http.request", "body": body, "more_body": False}]

    async def receive():
        if messages:
            return messages.pop(0)
        await asyncio.Event().wait()

    await app(scope, receive, send)


def test_the_end_of_a_stream_at_its_deadline_waits_for_the_client_at_most_the_write_timeout(
        held_whoami):
    # The headers went out, then the client stopped reading. At
    # max_stream_secs the guard ends the stream; that last write is bounded
    # too, so the slot is freed instead of waiting on the client forever.
    async def go():
        app, issuer = make_app(max_stream_secs=0.3, write_timeout_secs=0.3)
        send, sent = stalled_send(after=1)
        async with app.router.lifespan_context(app), audit_lines() as audit:
            t0 = time.monotonic()
            await asyncio.wait_for(asgi_call(app, mint(issuer, "stuck-1"), send), 10)
            elapsed = time.monotonic() - t0
            assert app.state.guard.streams.active == 0
        assert 0.5 < elapsed < 5, elapsed
        assert [m["type"] for m in sent] == ["http.response.start"]
        assert sent[0]["status"] == 200
        (line,) = audit.of("stream_closed")
        assert line["reason"] == "max_stream_secs" and line["identity"] == "stuck-1"
        assert app.state.metrics.requests[200] == 1
    asyncio.run(go())


def test_a_client_that_takes_no_response_at_all_is_dropped_after_the_write_timeout():
    async def go():
        app, issuer = make_app(max_stream_secs=60, write_timeout_secs=0.3)
        send, sent = stalled_send(after=0)
        async with app.router.lifespan_context(app), audit_lines() as audit:
            t0 = time.monotonic()
            await asyncio.wait_for(asgi_call(app, mint(issuer, "stuck-2"), send), 10)
            assert time.monotonic() - t0 < 5
            assert app.state.guard.streams.active == 0
            # The same identity is served again at once.
            async with client(app, mint(issuer, "stuck-2")) as http:
                assert (await http.post("/mcp", json=call(), headers=ACCEPT)).status_code == 200
        assert sent == []
        (line,) = audit.of("stream_closed")
        assert line["reason"] == "write_timeout" and line["identity"] == "stuck-2"
        assert "status" not in line  # nothing was sent
        assert app.state.metrics.requests[0] == 1  # code 0: no response went out
    asyncio.run(go())


def test_anonymous_callers_have_their_own_pool_and_every_answer_closes_the_connection():
    async def go():
        app, issuer = make_app(anon_streams=1, total_streams=1)
        guard = app.state.guard
        async with app.router.lifespan_context(app), audit_lines() as audit:
            # The only anonymous slot is taken...
            assert guard.anon_streams.enter("ip:203.0.113.1", 8) is None
            async with client(app, ip="203.0.113.2") as anonymous:
                full = await anonymous.post("/mcp", json=call(), headers=ACCEPT)
                doc = await anonymous.get("/.well-known/oauth-protected-resource")
            assert full.status_code == 503 and full.json()["error"] == "overloaded"
            assert doc.status_code == 503
            assert full.headers["connection"] == doc.headers["connection"] == "close"
            # ...and a signed-in user still gets the process's only slot.
            async with client(app, mint(issuer), ip="203.0.113.2") as user:
                ok = await user.post("/mcp", json=call(), headers=ACCEPT)
            assert ok.status_code == 200 and ok.headers.get("connection") != "close"
            guard.anon_streams.leave("ip:203.0.113.1")
            async with client(app, ip="203.0.113.2") as anonymous:
                denied = await anonymous.post("/mcp", json=call(), headers=ACCEPT)
                doc = await anonymous.get("/.well-known/oauth-protected-resource")
            assert denied.status_code == 401 and denied.headers["connection"] == "close"
            assert doc.status_code == 200 and doc.headers["connection"] == "close"
        assert [e["reason"] for e in audit.of("rate_limited")] == ["anon_streams"] * 2
        assert app.state.metrics.security_events[("rate_limited", "anon_streams")] == 2
        assert app.state.metrics.security_events[("rate_limited", "total_streams")] == 0
    asyncio.run(go())
