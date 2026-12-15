"""Shared setup for the in-process remote MCP endpoint tests: an app with
chosen limits, tokens for any identity, and clients with a chosen IP."""
import contextlib
import json
import logging

import httpx

import mcp_remote  # noqa: F401  (puts mcp_server/ on sys.path)
from mcp_remote import audit as audit_mod
from mcp_remote.app import create_app
from mcp_remote.limits import Limits
from stub_control_plane.tokens import TokenIssuer

ISSUER = "http://127.0.0.1:9300"
RESOURCE = "http://mcp.test/mcp"
SERVICE_KEY = "service-key-" + "k" * 31
ACCEPT = {"Accept": "application/json, text/event-stream", "Content-Type": "application/json"}


def make_app(cp_url="http://127.0.0.1:1", metrics_addr=None, **limits):
    """An app whose control plane is unreachable (bus tools fail fast) and
    whose verifier trusts the returned issuer."""
    app = create_app(resource_url=RESOURCE, issuer=ISSUER, nats_url="nats://127.0.0.1:1",
                     cp_url=cp_url, service_key=SERVICE_KEY, limits=Limits(**limits),
                     metrics_addr=metrics_addr)
    issuer = TokenIssuer(ISSUER)
    app.state.verifier.load_jwks(issuer.jwks())
    return app, issuer


def mint(issuer, identity="claude-web-7", **over):
    args = dict(subject="dev-user", client_id="c1", audience=RESOURCE, scopes=["acs:hub"],
                tenant="T_A", identity=identity, ttl_secs=600)
    args.update(over)
    return issuer.mint(**args).token


def client(app, token=None, ip="198.51.100.1"):
    headers = {"Authorization": f"Bearer {token}"} if token else {}
    return httpx.AsyncClient(
        transport=httpx.ASGITransport(app=app, client=(ip, 51000)),
        base_url="http://mcp.test", headers=headers, timeout=30.0)


def call(name="whoami", args=None, rpc_id=1):
    return {"jsonrpc": "2.0", "id": rpc_id, "method": "tools/call",
            "params": {"name": name, "arguments": args or {}}}


def tool_result(resp):
    """``(is_error, payload)`` of a tools/call response (SSE or JSON)."""
    text = resp.text
    if resp.headers.get("content-type", "").startswith("text/event-stream"):
        text = next(line[5:] for line in text.splitlines() if line.startswith("data:"))
    body = json.loads(text)["result"]
    return body["isError"], json.loads(body["content"][0]["text"])


class AuditCapture(logging.Handler):
    """Every audit line emitted while attached, parsed."""

    def __init__(self):
        super().__init__(logging.INFO)
        self.raw: list[str] = []

    def emit(self, record):
        self.raw.append(record.getMessage())

    @property
    def events(self):
        return [json.loads(line) for line in self.raw]

    def of(self, event, reason=None):
        return [e for e in self.events
                if e["event"] == event and reason in (None, e["reason"])]


@contextlib.asynccontextmanager
async def audit_lines():
    """``async with audit_lines() as audit``: capture the audit log."""
    capture = AuditCapture()
    log = logging.getLogger(audit_mod.LOGGER_NAME)
    old_level = log.level
    log.setLevel(logging.INFO)
    log.addHandler(capture)
    try:
        yield capture
    finally:
        log.removeHandler(capture)
        log.setLevel(old_level)
