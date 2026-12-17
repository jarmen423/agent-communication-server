"""Remote MCP endpoint under abuse, in process (ASGI, no sockets, no NATS).

One identity or one client IP floods the endpoint while others use it
normally. The flooder gets ``429`` + ``Retry-After``; everybody else's
requests all succeed. test_remote_mcp_flood.py repeats the flood against a
real server process.
"""
import asyncio
import json
import math
import time

import pytest

from remote_mcp_app import ACCEPT, audit_lines, call, client, make_app, mint, tool_result
from mcp_remote import handlers


def test_flooding_identity_is_throttled_and_others_lose_nothing():
    async def go():
        app, issuer = make_app(identity_rate=5, identity_burst=20, identity_streams=0)
        flood, per_legit, legit_ids = 300, 15, [f"legit-{i}" for i in range(8)]

        async def one(http, expect=None):
            resp = await http.post("/mcp", json=call(), headers=ACCEPT)
            if resp.status_code == 200 and expect:
                assert tool_result(resp)[1]["data"]["identity"] == expect
            return resp

        async with app.router.lifespan_context(app), audit_lines() as audit:
            abuser = client(app, mint(issuer, "abuser-1"), ip="203.0.113.9")
            # The legitimate identities share the abuser's IP: chat platforms
            # send every user's calls from the same few addresses.
            legit = {i: client(app, mint(issuer, i), ip="203.0.113.9") for i in legit_ids}
            started = time.monotonic()
            jobs = [one(abuser) for _ in range(flood)]
            for ident, http in legit.items():
                jobs += [one(http, ident) for _ in range(per_legit)]
            # Interleave, so the legitimate calls arrive in the middle of the flood.
            order = sorted(range(len(jobs)), key=lambda n: (n * 7919) % len(jobs))
            done = await asyncio.gather(*(jobs[n] for n in order))
            elapsed = time.monotonic() - started
            results = dict(zip(order, done))
            for http in (abuser, *legit.values()):
                await http.aclose()

        flooded = [results[n] for n in range(flood)]
        others = [results[n] for n in range(flood, len(jobs))]
        ok = [r for r in flooded if r.status_code == 200]
        refused = [r for r in flooded if r.status_code == 429]
        assert len(ok) + len(refused) == flood  # nothing but 200 and 429
        # The burst, plus what the bucket refilled while the flood ran.
        assert 20 <= len(ok) <= 20 + math.ceil(5 * elapsed) + 1, (len(ok), elapsed)
        assert len(refused) >= flood - 20 - math.ceil(5 * elapsed) - 1
        for resp in refused:
            assert resp.headers["retry-after"].isdigit() and int(resp.headers["retry-after"]) >= 1
            assert resp.headers["content-type"] == "application/json"
            assert resp.json()["error"] == "rate_limited"
        # Zero dropped requests for everybody else.
        assert [r.status_code for r in others] == [200] * (per_legit * len(legit_ids))

        metrics = app.state.metrics
        assert metrics.security_events[("rate_limited", "identity_rate")] == len(refused)
        assert metrics.requests[429] == len(refused)
        assert metrics.requests[200] == len(ok) + len(others)
        lines = audit.of("rate_limited")
        assert lines and {e["identity"] for e in lines} == {"abuser-1"}
        assert all(e["status"] == 429 and e["tenant"] == "T_A" and e["retry_after"] >= 1
                   for e in lines)
        # Every refusal is accounted for: written, or counted as suppressed.
        assert len(lines) + metrics.audit_suppressed == len(refused)
        return len(ok), len(refused), len(others), elapsed

    ok, refused, others, elapsed = asyncio.run(go())
    print(f"\nflood (in process): abuser {ok} x 200 + {refused} x 429 of 300; "
          f"8 other identities {others}/{others} x 200; {elapsed:.2f}s")


def test_retry_after_is_honoured():
    async def go():
        app, issuer = make_app(identity_rate=4, identity_burst=2, identity_streams=0)
        async with app.router.lifespan_context(app), client(app, mint(issuer)) as http:
            first = [await http.post("/mcp", json=call(), headers=ACCEPT) for _ in range(3)]
            assert [r.status_code for r in first] == [200, 200, 429]
            wait = int(first[-1].headers["retry-after"])
            assert wait == 1  # a quarter second at 4/s, rounded up to a whole second
            await asyncio.sleep(wait)
            again = await http.post("/mcp", json=call(), headers=ACCEPT)
            assert again.status_code == 200  # waiting as told is enough
    asyncio.run(go())


def test_anonymous_flood_is_limited_per_ip_and_never_blocks_an_identity():
    async def go():
        app, issuer = make_app(ip_rate=1, ip_burst=5, ip_streams=0)
        async with app.router.lifespan_context(app), audit_lines() as audit:
            async with client(app, ip="203.0.113.50") as flooder:
                got = [(await flooder.post("/mcp", json=call(), headers=ACCEPT)).status_code
                       for _ in range(40)]
            assert got[:5] == [401] * 5 and set(got[5:]) == {429}
            # The discovery document is limited too: it is the same anonymous caller.
            async with client(app, ip="203.0.113.50") as flooder:
                doc = await flooder.get("/.well-known/oauth-protected-resource")
            assert doc.status_code == 429 and int(doc.headers["retry-after"]) >= 1
            # Another address is untouched, and so is its discovery flow.
            async with client(app, ip="203.0.113.51") as other:
                assert (await other.post("/mcp", json=call(), headers=ACCEPT)).status_code == 401
                assert (await other.get("/.well-known/oauth-protected-resource")).status_code == 200
            # A verified identity behind the flooded address is not limited by it.
            async with client(app, mint(issuer), ip="203.0.113.50") as user:
                resp = await user.post("/mcp", json=call(), headers=ACCEPT)
            assert resp.status_code == 200 and not tool_result(resp)[0]
            # IPv6: the whole /64 is one caller.
            v6 = [f"2001:db8:0:1::{n:x}" for n in range(1, 9)]
            codes = []
            for ip in v6:
                async with client(app, ip=ip) as http:
                    codes.append((await http.post("/mcp", json=call(), headers=ACCEPT)).status_code)
            assert codes == [401] * 5 + [429] * 3
        limited = audit.of("rate_limited", "ip_rate")
        assert {e["client_ip"] for e in limited} == {"203.0.113.50", "2001:db8:0:1::/64"}
        assert all("identity" not in e for e in limited)
        assert app.state.metrics.security_events[("rate_limited", "ip_rate")] == 35 + 1 + 3
        assert app.state.metrics.security_events[("auth_failure", "missing_token")] == 5 + 1 + 5
    asyncio.run(go())


def test_healthz_is_never_limited_and_metrics_are_not_public():
    async def go():
        app, _ = make_app(ip_rate=1, ip_burst=1, total_streams=1)
        async with app.router.lifespan_context(app), client(app) as http:
            assert [(await http.get("/healthz")).status_code for _ in range(30)] == [200] * 30
            # Health checks spent none of this address's budget of one request,
            # and the counters are not served on the public port.
            assert (await http.get("/metrics")).status_code == 404
            assert (await http.get("/metrics")).status_code == 429
        assert app.state.metrics.security_events[("rate_limited", "ip_rate")] == 1
    asyncio.run(go())


@pytest.mark.parametrize("anonymous", [False, True])
def test_declared_body_over_the_cap_is_refused_before_it_is_read(anonymous):
    async def go():
        app, issuer = make_app(max_body_bytes=4096)
        token = None if anonymous else mint(issuer)
        async with app.router.lifespan_context(app), audit_lines() as audit, \
                client(app, token) as http:
            big = call(args={"pad": "x" * 10_000})
            resp = await http.post("/mcp", json=big, headers=ACCEPT)
            assert resp.status_code == 413 and resp.json()["error"] == "payload_too_large"
            if not anonymous:
                assert (await http.post("/mcp", json=call(), headers=ACCEPT)).status_code == 200
        (line,) = audit.of("payload_rejected")
        assert line["reason"] == "content_length" and line["limit"] == 4096
        assert line["size"] > 10_000 and line["status"] == 413
        assert app.state.metrics.tool_calls.total() == (0 if anonymous else 1)
    asyncio.run(go())


def test_chunked_body_over_the_cap_is_cut_off_and_anonymous_bodies_are_not_read():
    async def go():
        app, issuer = make_app(max_body_bytes=4096)
        pulled = 0

        async def body(chunks=64, pause=0.0):  # no Content-Length: chunked
            nonlocal pulled
            for _ in range(chunks):
                pulled += 1
                await asyncio.sleep(pause)
                yield b"x" * 512

        async with app.router.lifespan_context(app), audit_lines() as audit:
            async with client(app, mint(issuer)) as http:
                resp = await http.post("/mcp", content=body(), headers=ACCEPT)
            assert resp.status_code == 413
            assert pulled <= 10  # stopped at the cap, not after all 32 KiB
            pulled = 0
            async with client(app) as http:
                resp = await http.post("/mcp", content=body(), headers=ACCEPT)
            assert resp.status_code == 401 and pulled == 0  # refused on the headers alone
        (line,) = audit.of("payload_rejected")
        assert line["reason"] == "body_stream" and 4096 < line["size"] <= 4096 + 512
    asyncio.run(go())


def test_a_stalled_body_times_out():
    async def go():
        app, issuer = make_app(body_timeout_secs=0.2)

        async def stalled():
            yield b'{"jsonrpc":'
            await asyncio.sleep(30)
            yield b"}"

        async with app.router.lifespan_context(app), audit_lines() as audit, \
                client(app, mint(issuer)) as http:
            t0 = time.monotonic()
            resp = await http.post("/mcp", content=stalled(), headers=ACCEPT)
            assert resp.status_code == 408 and time.monotonic() - t0 < 5
        assert audit.of("payload_rejected")[0]["reason"] == "body_timeout"
    asyncio.run(go())


@pytest.fixture
def held_calls(monkeypatch):
    """whoami blocks until ``release`` is set, so calls stay in flight."""
    release = asyncio.Event()
    real = handlers.HANDLERS["whoami"]

    async def slow(args):
        await release.wait()
        return await real(args)

    monkeypatch.setitem(handlers.HANDLERS, "whoami", slow)
    return release


async def _until(predicate, timeout=5.0):
    deadline = time.monotonic() + timeout
    while not predicate():
        assert time.monotonic() < deadline, "condition not reached"
        await asyncio.sleep(0.01)


def test_stream_caps_per_identity_and_in_total(held_calls):
    async def go():
        app, issuer = make_app(identity_streams=2, total_streams=3)
        streams = app.state.guard.streams
        async with app.router.lifespan_context(app), audit_lines() as audit:
            greedy = client(app, mint(issuer, "greedy-1"))
            other = client(app, mint(issuer, "other-1"))
            third = client(app, mint(issuer, "third-1"))
            held = [asyncio.ensure_future(greedy.post("/mcp", json=call(), headers=ACCEPT))
                    for _ in range(2)]
            await _until(lambda: streams.held("id:T_A/greedy-1") == 2)
            over = await greedy.post("/mcp", json=call(), headers=ACCEPT)
            assert over.status_code == 429 and over.json()["error"] == "too_many_streams"
            assert over.headers["retry-after"] == "1"
            # Another identity still gets a stream: the third and last of the process.
            held.append(asyncio.ensure_future(other.post("/mcp", json=call(), headers=ACCEPT)))
            await _until(lambda: streams.active == 3)
            full = await third.post("/mcp", json=call(), headers=ACCEPT)
            assert full.status_code == 503 and full.json()["error"] == "overloaded"
            assert full.headers["retry-after"] == "1"
            assert (await third.get("/healthz")).status_code == 200
            held_calls.set()
            assert [r.status_code for r in await asyncio.gather(*held)] == [200, 200, 200]
            await _until(lambda: streams.active == 0)
            assert (await greedy.post("/mcp", json=call(), headers=ACCEPT)).status_code == 200
            for http in (greedy, other, third):
                await http.aclose()
        assert [e["identity"] for e in audit.of("rate_limited", "identity_streams")] == ["greedy-1"]
        assert [e["identity"] for e in audit.of("rate_limited", "total_streams")] == ["third-1"]
        assert app.state.metrics.requests[503] == 1 and app.state.metrics.requests[429] == 1
    asyncio.run(go())


def test_a_stream_that_outlives_the_limit_is_closed_and_its_slot_freed(held_calls):
    async def go():
        app, issuer = make_app(max_stream_secs=0.3, identity_streams=1)
        async with app.router.lifespan_context(app), audit_lines() as audit, \
                client(app, mint(issuer, "squatter-1")) as http:
            t0 = time.monotonic()
            resp = await http.post("/mcp", json=call(), headers=ACCEPT)
            assert 0.25 < time.monotonic() - t0 < 5
            assert resp.status_code == 200 and "result" not in resp.text  # ended, not answered
            assert app.state.guard.streams.active == 0
            held_calls.set()
            assert (await http.post("/mcp", json=call(), headers=ACCEPT)).status_code == 200
        (line,) = audit.of("stream_closed")
        assert line["reason"] == "max_stream_secs" and line["identity"] == "squatter-1"
    asyncio.run(go())


def test_a_batch_cannot_multiply_calls_per_token():
    async def go():
        app, issuer = make_app(identity_rate=1, identity_burst=1)
        async with app.router.lifespan_context(app), client(app, mint(issuer)) as http:
            batch = [call(rpc_id=n) for n in range(50)]
            resp = await http.post("/mcp", content=json.dumps(batch), headers=ACCEPT)
            assert resp.status_code == 400  # MCP has no batching: one message per request
        assert app.state.metrics.tool_calls.total() == 0
    asyncio.run(go())


def test_limits_can_be_turned_off():
    async def go():
        app, issuer = make_app(identity_rate=0, identity_burst=0, ip_rate=0, ip_burst=0,
                               identity_streams=0, ip_streams=0, total_streams=0,
                               anon_streams=0, max_body_bytes=0, max_stream_secs=0,
                               body_timeout_secs=0, write_timeout_secs=0)
        async with app.router.lifespan_context(app), client(app, mint(issuer)) as http:
            codes = await asyncio.gather(*(http.post("/mcp", json=call(), headers=ACCEPT)
                                           for _ in range(150)))
            assert {r.status_code for r in codes} == {200}
            big = await http.post("/mcp", json=call(args={"pad": "x" * 3_000_000}),
                                  headers=ACCEPT)
            assert big.status_code == 200  # no cap of ours; the tool refuses the argument
            assert tool_result(big)[0]
            async with client(app) as anonymous:
                assert {(await anonymous.post("/mcp", json=call(), headers=ACCEPT)).status_code
                        for _ in range(100)} == {401}
    asyncio.run(go())
