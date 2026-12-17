"""Remote MCP endpoint hardening, in-process (no NATS):

- task readers survive any JSON ``payload`` (the router passes it through
  as any value) and a non-object ``meta``;
- the JWKS refetch is throttled whether or not keys are loaded;
- ids are matched as whole strings (no trailing newline), and
  ``close_session`` takes the same session id as the other session tools.
"""
from types import SimpleNamespace

import httpx
import pytest

import mcp_remote  # noqa: F401  (puts mcp_server/ on sys.path)
import hub_connection as conn
from hub_primitives import TaskTracker, is_task_completion, summarize_env
from mcp_remote import auth, handlers, stored
from mcp_remote.handlers import HANDLERS
from mcp_remote.tools import SESSION_ID, TOOLS
from stub_control_plane.tokens import TokenIssuer
from test_remote_mcp import ISSUER, RESOURCE, _env, _FakeStream, mint

TASK_ID = "abcd1234-0000-0000-0000-000000000000"
SUBJECT = "channel.task.abcd1234"
NON_OBJECTS = [["x"], "text", 7, None, True]


# ── 1. readers vs non-object payload / meta ──


@pytest.mark.asyncio
@pytest.mark.parametrize("junk", NON_OBJECTS)
async def test_non_object_payload_does_not_wedge_hosted_task_reads(monkeypatch, junk):
    """Any identity in the tenant can post ``"payload": ["x"]`` on a task
    channel. TaskView re-reads the channel from sequence 1 on every call, so
    one such envelope used to fail get_task_result/cancel_task for good."""
    stream = _FakeStream([
        (SUBJECT, {"meta": {"id": "j1", "from": "mallory", "kind": "message",
                            "reply_to": TASK_ID}, "payload": junk}),
        (SUBJECT, {"meta": {"id": "j2", "from": "w1", "kind": "status"}, "payload": junk}),
        # Correlated and from the worker, but not an object: not the result.
        (SUBJECT, {"meta": {"id": "j3", "from": "w1", "kind": "message",
                            "reply_to": TASK_ID}, "payload": junk}),
        (SUBJECT, _env("w1", "message", {"status": "done", "result": "42",
                                         "task_id": TASK_ID})),
    ])

    async def get_nc():
        return stream

    monkeypatch.setattr(conn, "get_nc", get_nc)
    monkeypatch.setattr(conn, "identity", lambda: "alice")
    out = await handlers._get_task_result({"task_id": TASK_ID, "worker": "w1", "wait_secs": 0})
    assert out["ok"] and out["data"]["state"] == "done" and out["data"]["result"] == "42"
    out = await handlers._cancel_task({"task_id": TASK_ID, "worker": "w1", "wait_secs": 0})
    assert out["ok"] and "already finished" in out["data"]["note"]


@pytest.mark.asyncio
@pytest.mark.parametrize("junk", NON_OBJECTS)
async def test_local_and_hosted_readers_skip_non_object_meta_and_payload(monkeypatch, junk):
    monkeypatch.setattr(conn, "identity", lambda: "alice")
    tracker = TaskTracker(TASK_ID, "task.abcd1234", "w1")
    view = stored.TaskView(TASK_ID, "w1", "alice")
    for env in ({"meta": junk, "payload": {"status": "done", "task_id": TASK_ID}},
                {"meta": {"kind": "message", "from": "w1", "reply_to": TASK_ID},
                 "payload": junk},
                {"meta": {"kind": "status", "from": "w1"}, "payload": junk},
                {"payload": {"rejected": True, "refused_sender": "alice",
                             "message_id": TASK_ID}}):
        assert not is_task_completion(env, TASK_ID, "w1", "alice")
        await tracker._feed(env)
        view._feed(env)
    assert not tracker.done.is_set() and view.state == "running"
    done = _env("w1", "message", {"status": "done", "result": "ok", "task_id": TASK_ID})
    await tracker._feed(done)
    view._feed(done)
    assert tracker.state == "done" and view.state == "done"


@pytest.mark.parametrize("junk", NON_OBJECTS)
def test_summarize_env_survives_non_object_meta(junk):
    out = summarize_env({"seq": 3, "env": {"meta": junk, "payload": junk}})
    assert out["seq"] == 3 and out["id"] is None and out["from"] is None
    assert out["payload"] == junk


# ── 2. JWKS refetch throttle ──


class _Jwks:
    """Answers the verifier's JWKS fetches and counts them."""

    def __init__(self, monkeypatch, status: int, doc: dict) -> None:
        self.calls, self.status, self.doc = 0, status, doc
        real = httpx.AsyncClient

        def handler(request):
            self.calls += 1
            return httpx.Response(self.status, json=self.doc)

        monkeypatch.setattr(httpx, "AsyncClient", lambda **kw: real(
            transport=httpx.MockTransport(handler), **kw))


def _clock(monkeypatch, start: float) -> list[float]:
    now = [start]
    monkeypatch.setattr(auth, "time", SimpleNamespace(monotonic=lambda: now[0]))
    return now


@pytest.mark.asyncio
@pytest.mark.parametrize("status,doc", [(503, {}), (200, {"keys": []})])
async def test_jwks_fetch_is_throttled_while_no_key_is_loaded(monkeypatch, status, doc):
    """Control plane down, or serving an empty JWKS: 25 requests with a kid
    used to mean 25 fetches. Now it is one per JWKS_MIN_REFRESH."""
    jwks = _Jwks(monkeypatch, status, doc)
    now = _clock(monkeypatch, 5.0)  # 5 s after boot: the first fetch still happens
    verifier = auth.JwksTokenVerifier(issuer=ISSUER, resource=RESOURCE)
    issuer = TokenIssuer(ISSUER)
    for _ in range(25):
        assert await verifier.verify_token(mint(issuer)) is None
    assert jwks.calls == 1
    # The control plane is back: after the window, one fetch and tokens verify.
    now[0] += auth.JWKS_MIN_REFRESH + 1
    jwks.status, jwks.doc = 200, issuer.jwks()
    for _ in range(5):
        assert (await verifier.verify_token(mint(issuer))).identity == "claude-web-7"
    assert jwks.calls == 2


@pytest.mark.asyncio
async def test_unknown_kid_refetch_stays_throttled(monkeypatch):
    issuer, rotated = TokenIssuer(ISSUER), TokenIssuer(ISSUER)
    jwks = _Jwks(monkeypatch, 200, issuer.jwks())
    now = _clock(monkeypatch, 1000.0)
    verifier = auth.JwksTokenVerifier(issuer=ISSUER, resource=RESOURCE)
    assert await verifier.verify_token(mint(issuer)) is not None
    for _ in range(25):
        assert await verifier.verify_token(mint(rotated)) is None
    assert jwks.calls == 1
    now[0] += auth.JWKS_MIN_REFRESH + 1
    jwks.doc = {"keys": issuer.jwks()["keys"] + rotated.jwks()["keys"]}  # key rotation
    assert await verifier.verify_token(mint(rotated)) is not None
    assert jwks.calls == 2


# ── 3. ids matched whole; close_session constrained ──


async def _reached_nats():
    raise RuntimeError("reached NATS")


@pytest.mark.asyncio
@pytest.mark.parametrize("name,args", [
    ("get_task_result", {"task_id": "abcd1234\n", "worker": "w1"}),
    ("get_task_result", {"task_id": "abcd1234", "worker": "w1\n"}),
    ("get_task_result", {"task_id": "abcd1234", "worker": "w1", "cursor": "0\n"}),
    ("cancel_task", {"task_id": "abcd1234", "worker": "w1\n"}),
    ("delegate", {"to": "w1\n", "prompt": "x"}),
    ("start_session", {"worker": "w1\n", "prompt": "x"}),
    ("send_to_session", {"session_id": "s1\n", "message": "x"}),
    ("session_replies", {"session_id": "s1\n"}),
    ("close_session", {"session_id": "s1\n"}),
    ("close_session", {"session_id": "x.inbox.>"}),
    ("close_session", {"session_id": "*"}),
])
async def test_ids_must_match_whole(name, args):
    """jsonschema checks ``pattern`` with re.search, where ``$`` also matches
    before a final newline; and close_session took any string, so
    ``x.inbox.>`` went into ``hub.pub.<me>.session.x.inbox.>``."""
    with conn.bound("claude-web-7", _reached_nats):
        out = await HANDLERS[name](args)
    assert not out["ok"] and "invalid arguments" in out["error"], out


@pytest.mark.asyncio
@pytest.mark.parametrize("name,args", [
    ("session_replies", {"session_id": "s1"}),
    ("close_session", {"session_id": "a1b2c3d4"}),
    ("get_task_result", {"task_id": "abcd1234", "worker": "w1", "wait_secs": 0,
                         "cursor": "0"}),
])
async def test_valid_ids_still_reach_the_hub(name, args):
    with conn.bound("claude-web-7", _reached_nats):
        out = await HANDLERS[name](args)
    assert not out["ok"] and "reached NATS" in out["error"], out


def test_close_session_takes_the_session_id_of_the_other_session_tools():
    by_name = {t.name: t for t in TOOLS}
    for name in ("send_to_session", "session_replies", "close_session"):
        assert by_name[name].inputSchema["properties"]["session_id"] == SESSION_ID, name
