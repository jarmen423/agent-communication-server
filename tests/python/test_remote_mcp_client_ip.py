"""Which client IP the remote MCP endpoint limits an anonymous request by.

Regression tests for M-3 of the 2026-12-15 review: uvicorn believed
``X-Forwarded-For`` from 127.0.0.1 by default, so behind any same-host
front end that passed the client's header through (or for any local
client) a forged header gave every request a fresh per-IP bucket. Now no
proxy is trusted unless ``--forwarded-allow-ips`` names it, and ``*`` is
refused.
"""
import os
import socket
import subprocess
import sys
import time
from pathlib import Path

import httpx
import pytest

from mcp_remote.__main__ import parse_args, trusted_proxies

REPO = Path(__file__).resolve().parents[2]
BASE = ["--resource-url", "http://127.0.0.1:1/mcp", "--issuer", "http://127.0.0.1:1",
        "--service-key-file", "unused"]


@pytest.fixture
def clean_env(monkeypatch):
    for name in list(os.environ):
        if name.startswith("MCP_REMOTE_"):
            monkeypatch.delenv(name)
    # uvicorn's own variable, set to the worst value: it must not count.
    monkeypatch.setenv("FORWARDED_ALLOW_IPS", "*")
    return monkeypatch


def test_no_proxy_is_trusted_unless_one_is_named(clean_env):
    assert parse_args(BASE).trusted_proxies == []
    named = parse_args(BASE + ["--forwarded-allow-ips", " 10.0.0.5, 10.1.2.3/24,::1 "])
    assert named.trusted_proxies == ["10.0.0.5", "10.1.2.0/24", "::1"]
    clean_env.setenv("MCP_REMOTE_FORWARDED_ALLOW_IPS", "192.0.2.10")
    assert parse_args(BASE).trusted_proxies == ["192.0.2.10"]
    # The flag wins over the variable, even when it is empty.
    assert parse_args(BASE + ["--forwarded-allow-ips", ""]).trusted_proxies == []


@pytest.mark.parametrize("value", ["*", "10.0.0.5,*", "0.0.0.0/0", "::/0",
                                   "proxy.internal", "10.0.0.300"])
def test_a_proxy_list_that_would_trust_anybody_is_refused(clean_env, value, capsys):
    with pytest.raises(ValueError):
        trusted_proxies(value)
    with pytest.raises(SystemExit):
        parse_args(BASE + ["--forwarded-allow-ips", value])
    assert "--forwarded-allow-ips" in capsys.readouterr().err


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def run_endpoint(tmp_path, *flags):
    """``python -m mcp_remote`` with a tight per-IP limit: ``(port, proc, log)``."""
    port, key = free_port(), tmp_path / "service.key"
    key.write_text("client-ip-test-service-key-" + "x" * 16)
    log = tmp_path / f"endpoint-{port}.log"
    env = {k: v for k, v in os.environ.items() if not k.startswith("MCP_REMOTE_")}
    env["FORWARDED_ALLOW_IPS"] = "*"  # uvicorn's own variable: ignored
    with open(log, "w") as out:
        proc = subprocess.Popen(
            [sys.executable, "-m", "mcp_remote", "--port", str(port),
             "--resource-url", f"http://127.0.0.1:{port}/mcp",
             "--issuer", "http://127.0.0.1:1", "--nats-url", "nats://127.0.0.1:1",
             "--service-key-file", str(key), "--audit-log", "off",
             "--ip-rate-limit", "0.01", "--ip-rate-burst", "3", *flags],
            cwd=REPO, env=env, stdout=out, stderr=subprocess.STDOUT)
    deadline = time.time() + 30
    while True:
        assert proc.poll() is None, log.read_text()
        try:
            if httpx.get(f"http://127.0.0.1:{port}/healthz", timeout=1).status_code == 200:
                return port, proc, log
        except httpx.HTTPError:
            pass
        assert time.time() < deadline, "endpoint did not start"
        time.sleep(0.1)


def stop(proc):
    proc.terminate()
    try:
        proc.wait(timeout=15)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def forged(port, count=12):
    """Anonymous requests from 127.0.0.1, each naming a different client."""
    return [httpx.post(f"http://127.0.0.1:{port}/mcp", json={},
                       headers={"X-Forwarded-For": f"203.0.113.{n}"}, timeout=10).status_code
            for n in range(1, count + 1)]


def test_a_forged_x_forwarded_for_does_not_buy_a_fresh_bucket(tmp_path):
    port, proc, log = run_endpoint(tmp_path)
    try:
        # Every request is the TCP peer's: three get their 401, the rest 429.
        assert forged(port) == [401] * 3 + [429] * 9
    finally:
        stop(proc)
    assert "client IP: the TCP peer (X-Forwarded-For ignored" in log.read_text()


def test_a_named_proxy_is_believed(tmp_path):
    # The front end on 127.0.0.1 is named, so the address it reports is the
    # client's: twelve clients, twelve buckets.
    port, proc, log = run_endpoint(tmp_path, "--forwarded-allow-ips", "127.0.0.1")
    try:
        assert forged(port) == [401] * 12
    finally:
        stop(proc)
    assert "client IP: X-Forwarded-For from 127.0.0.1" in log.read_text()


def test_the_endpoint_will_not_start_trusting_everybody(tmp_path):
    key = tmp_path / "service.key"
    key.write_text("k" * 40)
    done = subprocess.run(
        [sys.executable, "-m", "mcp_remote", "--port", str(free_port()),
         "--resource-url", "http://127.0.0.1:1/mcp", "--issuer", "http://127.0.0.1:1",
         "--service-key-file", str(key), "--forwarded-allow-ips", "*"],
        cwd=REPO, capture_output=True, text=True, timeout=60)
    assert done.returncode == 2
    assert "would let any client choose its own IP" in done.stderr
