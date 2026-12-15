"""Flood a real remote MCP endpoint process over real sockets.

``python -m mcp_remote`` runs with its metrics listener and a file audit
log. One identity floods it while other identities make ordinary calls at
the same time. The flooder is answered ``429`` + ``Retry-After``; none of
the others' requests is dropped; the Prometheus counters and the audit file
account for every refusal; no token reaches the audit file or the process
log. No NATS is needed: the calls are ``whoami``.
"""
import asyncio
import json
import math
import os
import re
import socket
import stat
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import httpx
import pytest

from remote_mcp_app import ACCEPT, call, tool_result
from stub_control_plane.tokens import TokenIssuer

REPO = Path(__file__).resolve().parents[2]
RATE, BURST, STREAMS = 5, 20, 16
FLOOD, LEGIT_IDS, PER_LEGIT = 400, 6, 15


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


@pytest.fixture
def endpoint(tmp_path):
    """A running endpoint: ``(mcp_url, metrics_url, mint, audit_file, log_file, stop)``."""
    port, metrics_port = free_port(), free_port()
    jwks = ThreadingHTTPServer(("127.0.0.1", 0), BaseHTTPRequestHandler)
    issuer_url = f"http://127.0.0.1:{jwks.server_port}"
    issuer = TokenIssuer(issuer_url)
    resource = f"http://127.0.0.1:{port}/mcp"

    class Jwks(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            raw = json.dumps(issuer.jwks()).encode()
            self.send_response(200 if self.path == "/.well-known/jwks.json" else 404)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

    jwks.RequestHandlerClass = Jwks
    thread = threading.Thread(target=jwks.serve_forever, daemon=True)
    thread.start()

    key_file = tmp_path / "service.key"
    key_file.write_text("flood-test-service-key-" + "s" * 20)
    audit_file, log_file = tmp_path / "audit.jsonl", tmp_path / "endpoint.log"
    env = {k: v for k, v in os.environ.items() if not k.startswith("MCP_REMOTE_")}
    with open(log_file, "w") as log:
        proc = subprocess.Popen(
            [sys.executable, "-m", "mcp_remote", "--port", str(port),
             "--resource-url", resource, "--issuer", issuer_url,
             "--nats-url", "nats://127.0.0.1:1", "--service-key-file", str(key_file),
             "--metrics-addr", f"127.0.0.1:{metrics_port}", "--audit-log", str(audit_file),
             "--rate-limit", str(RATE), "--rate-burst", str(BURST),
             "--max-streams", str(STREAMS)],
            cwd=REPO, env=env, stdout=log, stderr=subprocess.STDOUT)

    def stop() -> int:
        if proc.poll() is None:
            proc.terminate()
        try:
            return proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            proc.kill()
            return proc.wait()

    def mint(identity: str) -> str:
        return issuer.mint(subject="dev-user", client_id="c1", audience=resource,
                           scopes=["acs:hub"], tenant="T_A", identity=identity,
                           ttl_secs=600).token

    try:
        deadline = time.time() + 30
        while True:
            assert proc.poll() is None, log_file.read_text()
            try:
                if httpx.get(f"http://127.0.0.1:{port}/healthz", timeout=1).status_code == 200:
                    break
            except httpx.HTTPError:
                pass
            assert time.time() < deadline, "endpoint did not start"
            time.sleep(0.1)
        yield (resource, f"http://127.0.0.1:{metrics_port}/metrics", mint, audit_file,
               log_file, stop)
    finally:
        stop()
        jwks.shutdown()
        jwks.server_close()
        thread.join(timeout=5)


def _counter(text: str, name: str, **labels: str) -> int:
    want = ",".join(f'{k}="{v}"' for k, v in labels.items())
    match = re.search(rf"^{name}{{{re.escape(want)}}} (\d+)$", text, re.M)
    assert match, f"{name}{{{want}}} not exported"
    return int(match[1])


def test_flood_against_a_live_endpoint(endpoint):
    url, metrics_url, mint, audit_file, log_file, stop = endpoint
    abuser_token = mint("flood-abuser")
    legit_tokens = {f"flood-legit-{n}": mint(f"flood-legit-{n}") for n in range(LEGIT_IDS)}

    async def go():
        unlimited = httpx.Limits(max_connections=None, max_keepalive_connections=0)
        async with httpx.AsyncClient(limits=unlimited, timeout=60.0) as http:
            async def one(token, expect=None):
                resp = await http.post(url, json=call(), headers={
                    **ACCEPT, "Authorization": f"Bearer {token}"})
                if resp.status_code == 200 and expect:
                    assert tool_result(resp)[1]["data"]["identity"] == expect
                return resp

            jobs = [one(abuser_token) for _ in range(FLOOD)]
            for ident, token in legit_tokens.items():
                jobs += [one(token, ident) for _ in range(PER_LEGIT)]
            order = sorted(range(len(jobs)), key=lambda n: (n * 7919) % len(jobs))
            started = time.monotonic()
            done = await asyncio.gather(*(jobs[n] for n in order))
            elapsed = time.monotonic() - started
            results = dict(zip(order, done))
            scraped = (await http.get(metrics_url)).text
            # Once the flood stops, the flooder is served again after Retry-After.
            last = max((int(r.headers["retry-after"]) for r in done
                        if r.status_code == 429), default=1)
            await asyncio.sleep(last)
            recovered = await one(abuser_token, "flood-abuser")
        return results, elapsed, scraped, recovered

    results, elapsed, scraped, recovered = asyncio.run(go())
    flooded = [results[n] for n in range(FLOOD)]
    others = [results[n] for n in range(FLOOD, len(results))]
    ok = [r for r in flooded if r.status_code == 200]
    refused = [r for r in flooded if r.status_code == 429]

    # The flooder: only 200 and 429, at most the burst plus the refill.
    assert len(ok) + len(refused) == FLOOD, {r.status_code for r in flooded}
    assert 1 <= len(ok) <= BURST + math.ceil(RATE * elapsed) + 1, (len(ok), elapsed)
    for resp in refused:
        assert resp.headers["retry-after"].isdigit() and int(resp.headers["retry-after"]) >= 1
        assert resp.json()["error"] in ("rate_limited", "too_many_streams")
    assert recovered.status_code == 200

    # Everybody else: zero dropped requests.
    assert [r.status_code for r in others] == [200] * (LEGIT_IDS * PER_LEGIT)

    # The counters account for every refusal, by cause.
    by_rate = _counter(scraped, "mcp_remote_security_events_total",
                       event="rate_limited", reason="identity_rate")
    by_streams = _counter(scraped, "mcp_remote_security_events_total",
                          event="rate_limited", reason="identity_streams")
    assert by_rate + by_streams == len(refused)
    assert _counter(scraped, "mcp_remote_http_requests_total", code="429") == len(refused)
    assert _counter(scraped, "mcp_remote_http_requests_total", code="200") == len(ok) + len(others)
    assert _counter(scraped, "mcp_remote_security_events_total",
                    event="rate_limited", reason="ip_rate") == 0
    suppressed = int(re.search(r"^mcp_remote_audit_suppressed_total (\d+)$", scraped, re.M)[1])
    dropped = int(re.search(r"^mcp_remote_audit_dropped_total (\d+)$", scraped, re.M)[1])
    assert dropped == 0

    assert stop() == 0  # a clean exit flushes the audit file
    raw_audit = audit_file.read_text()
    lines = [json.loads(line) for line in raw_audit.splitlines()]
    limited = [e for e in lines if e["event"] == "rate_limited"]
    assert limited and all(e["audit"] == 1 and e["component"] == "mcp-remote" for e in lines)
    assert {e["identity"] for e in limited} == {"flood-abuser"}  # nobody else was refused
    assert {e["tenant"] for e in limited} == {"T_A"}
    # Written lines plus lines left out by the flood limit = every refusal.
    assert len(limited) + suppressed == len(refused)
    assert stat.S_IMODE(audit_file.stat().st_mode) == 0o600

    # No credential in the audit file or in what the process logged.
    process_log = log_file.read_text()
    for token in (abuser_token, *legit_tokens.values()):
        for needle in (token, *token.split(".")):
            assert needle not in raw_audit and needle not in process_log
    assert "flood-test-service-key" not in raw_audit + process_log
    assert "eyJ" not in raw_audit

    print(f"\nflood (live process): abuser {len(ok)} x 200 + {len(refused)} x 429 of {FLOOD} "
          f"(identity_rate {by_rate}, identity_streams {by_streams}); "
          f"{LEGIT_IDS} other identities {len(others)}/{len(others)} x 200; "
          f"audit lines {len(limited)} + {suppressed} suppressed; {elapsed:.2f}s")
