"""Abuse limits on the remote MCP endpoint's HTTP requests.

Two ASGI layers share one :class:`GuardState`:

- :class:`AbuseGuard` runs after token verification, for every path but
  ``/healthz``. It takes a token from the caller's bucket (``429`` and
  ``Retry-After`` when there is none), refuses a declared body over the cap
  (``413``), admits the request against the caller's and the process's
  stream caps (``429`` / ``503``), closes a stream that outlives
  ``max_stream_secs`` or whose client stops reading, and audits
  authentication failures: a credential that was offered and refused,
  whatever then happens to the request, and the ``401``/``403`` the auth
  layer sends.
- :class:`BodyLimit` wraps only the MCP endpoint, behind the auth check, so
  an unauthenticated client's body is never read. It buffers the body up to
  the cap before the SDK sees the request, which also covers chunked bodies
  that declare no length.

The caller is the token's ``tenant/identity`` when the token verified,
otherwise the client IP (``limits.client_ip``). An identity is only ever
taken from a verified token, so nobody can spend another identity's budget.

No client can keep a slot by not reading what it is sent:

- Verified identities and anonymous callers are counted against separate
  process caps (``total_streams`` and ``anon_streams``), so anonymous traffic
  can never make the endpoint answer a signed-in user ``503``.
- Every response to an anonymous caller ends its connection
  (``Connection: close``). A client can't pipeline requests behind answers it
  never reads until a write blocks.
- Every write waits at most ``write_timeout_secs`` for the client, including
  the end of a stream at ``max_stream_secs``. When a client stops reading,
  its request is cancelled and its slot freed.
"""

from __future__ import annotations

import json
import math
from dataclasses import dataclass
from typing import Any

import anyio
import anyio.lowlevel
from mcp.server.auth.middleware.bearer_auth import AuthenticatedUser
from starlette.types import ASGIApp, Message, Receive, Scope, Send

from .audit import AuditLog
from .auth import AUTH_FAILURE_KEY, HubAccessToken
from .limits import Limits, RateLimiter, StreamGate, client_ip, retry_after
from .metrics import Metrics

STREAM_RETRY_SECS = 1  # Retry-After for a stream-cap refusal: a slot frees soon
BODY_METHODS = ("POST", "PUT", "PATCH")


class GuardState:
    """The limiters, counters and audit log of one endpoint process."""

    def __init__(self, limits: Limits, metrics: Metrics, audit: AuditLog) -> None:
        self.limits = limits
        self.metrics = metrics
        self.audit = audit
        self.identity_rate = RateLimiter(limits.identity_rate, limits.identity_burst,
                                         max_keys=limits.max_keys)
        self.ip_rate = RateLimiter(limits.ip_rate, limits.ip_burst, max_keys=limits.max_keys)
        self.streams = StreamGate(limits.total_streams)  # verified identities
        self.anon_streams = StreamGate(limits.anon_streams)  # everybody else
        metrics.gauge("mcp_remote_active_streams", "Requests and SSE streams in flight.",
                      lambda: self.streams.active + self.anon_streams.active)
        metrics.gauge("mcp_remote_active_anonymous_streams",
                      "Of those, requests from callers without a verified identity.",
                      lambda: self.anon_streams.active)
        metrics.gauge("mcp_remote_rate_limit_identities",
                      "Identities with a tracked token bucket.", lambda: len(self.identity_rate))
        metrics.gauge("mcp_remote_rate_limit_ips",
                      "Client IPs with a tracked token bucket.", lambda: len(self.ip_rate))


@dataclass(frozen=True)
class Caller:
    kind: str  # "identity" or "ip": which limits apply
    key: str  # the bucket key, namespaced by kind
    fields: dict[str, Any]  # who this is, for audit lines


def caller_of(scope: Scope) -> Caller:
    client = scope.get("client")
    ip = client_ip(client[0] if client else None)
    fields: dict[str, Any] = {"client_ip": ip, "method": scope.get("method"),
                              "path": scope.get("path")}
    user = scope.get("user")
    token = getattr(user, "access_token", None)
    if isinstance(user, AuthenticatedUser) and isinstance(token, HubAccessToken):
        fields.update(identity=token.identity, tenant=token.tenant,
                      client_id=token.client_id or None)
        return Caller("identity", f"id:{token.tenant}/{token.identity}", fields)
    return Caller("ip", f"ip:{ip}", fields)


async def write(send: Send, message: Message, timeout: float) -> bool:
    """Send one ASGI message. ``False`` when the client didn't take it within
    ``timeout`` seconds (``0``: wait as long as it takes)."""
    if not timeout:
        await send(message)
        return True
    with anyio.move_on_after(timeout) as waited:
        await send(message)
    return not waited.cancelled_caught


async def refuse(send: Send, status: int, error: str, description: str,
                 retry_secs: int | None = None, *, timeout: float = 0.0) -> bool:
    """A small JSON error response, with ``Retry-After`` when given. ``False``
    when the client stopped reading (``timeout`` as for :func:`write`)."""
    body = json.dumps({"error": error, "error_description": description}).encode()
    headers = [(b"content-type", b"application/json"),
               (b"content-length", str(len(body)).encode()),
               (b"cache-control", b"no-store")]
    if retry_secs is not None:
        headers.append((b"retry-after", str(retry_secs).encode()))
    return (await write(send, {"type": "http.response.start", "status": status,
                               "headers": headers}, timeout)
            and await write(send, {"type": "http.response.body", "body": body}, timeout))


def close_after(send: Send) -> Send:
    """``send`` with ``Connection: close`` on the response, so the server ends
    the connection once it is written and reads no request pipelined behind it."""

    async def closing(message: Message) -> None:
        if message["type"] == "http.response.start":
            headers = [(name, value) for name, value in message.get("headers", ())
                       if name.lower() != b"connection"]
            message = {**message, "headers": [*headers, (b"connection", b"close")]}
        await send(message)

    return closing


def _declared_length(scope: Scope) -> int | None:
    for name, value in scope.get("headers", ()):
        if name == b"content-length":
            try:
                return int(value)
            except ValueError:
                return None
    return None


class AbuseGuard:
    def __init__(self, app: ASGIApp, *, state: GuardState,
                 exempt: tuple[str, ...] = ("/healthz",)) -> None:
        self.app = app
        self.state = state
        self.exempt = exempt

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] != "http" or scope.get("path") in self.exempt:
            await self.app(scope, receive, send)
            return
        st, who = self.state, caller_of(scope)
        limits = st.limits
        anonymous = who.kind == "ip"
        if anonymous:
            send = close_after(send)
        # A credential that was offered and refused is recorded here, before
        # any limit can turn the request away. A request with no credential
        # is only a failure if it is answered 401 (see _serve).
        failure = scope.get(AUTH_FAILURE_KEY)
        offered = failure is not None and failure != "missing_token"
        if offered:
            st.audit.emit("auth_failure", failure, kid=scope.get(AUTH_FAILURE_KEY + ".kid"),
                          **who.fields)

        async def deny(status: int, event: str, reason: str, error: str, description: str,
                       retry_secs: int | None = None, **extra: Any) -> None:
            st.audit.emit(event, reason, status=status, retry_after=retry_secs,
                          **who.fields, **extra)
            st.metrics.requests[status] += 1
            await refuse(send, status, error, description, retry_secs,
                         timeout=limits.write_timeout_secs)

        limiter = st.ip_rate if anonymous else st.identity_rate
        wait = limiter.take(who.key)
        if wait > 0:
            await deny(429, "rate_limited", f"{who.kind}_rate", "rate_limited",
                       "Too many requests; retry after the Retry-After delay.",
                       retry_after(wait), limit=limiter.rate)
            return

        declared = _declared_length(scope)
        if limits.max_body_bytes and declared is not None and declared > limits.max_body_bytes:
            await deny(413, "payload_rejected", "content_length", "payload_too_large",
                       f"Request body is over the {limits.max_body_bytes} byte limit.",
                       size=declared, limit=limits.max_body_bytes)
            return

        # Anonymous callers have their own pool: they can't fill the one
        # signed-in users are served from.
        if anonymous:
            gate, per_caller, overall = st.anon_streams, limits.ip_streams, "anon_streams"
        else:
            gate, per_caller, overall = st.streams, limits.identity_streams, "total_streams"
        full = gate.enter(who.key, per_caller)
        if full == "caller":
            await deny(429, "rate_limited", f"{who.kind}_streams", "too_many_streams",
                       "Too many requests in flight; wait for one to finish.",
                       STREAM_RETRY_SECS, limit=per_caller)
            return
        if full == "total":
            await deny(503, "rate_limited", overall, "overloaded",
                       "The endpoint is at its stream limit; retry shortly.",
                       STREAM_RETRY_SECS, limit=gate.total)
            return
        try:
            await self._serve(scope, receive, send, who,
                              None if offered else failure or "rejected")
        finally:
            gate.leave(who.key)

    async def _serve(self, scope: Scope, receive: Receive, send: Send, who: Caller,
                     unaudited: str | None) -> None:
        """Run the app. ``unaudited`` is the reason to record if the auth
        layer answers 401, or None when the failure is already recorded."""
        st, limits = self.state, self.state.limits
        status, finished, stalled = 0, False, False

        async def tracking_send(message: Message) -> None:
            nonlocal status, finished, stalled
            if not await write(send, message, limits.write_timeout_secs):
                # The client stopped reading. End the request, which frees
                # its slot; nothing more is written to this connection.
                stalled = True
                lifetime.cancel()
                await anyio.lowlevel.checkpoint()  # delivers the cancellation
                return
            if message["type"] == "http.response.start":
                status = message["status"]
            elif message["type"] == "http.response.body" and not message.get("more_body"):
                finished = True

        try:
            with anyio.move_on_after(limits.max_stream_secs or math.inf) as lifetime:
                await self.app(scope, receive, tracking_send)
            if stalled:
                st.audit.emit("stream_closed", "write_timeout", status=status or None,
                              limit=limits.write_timeout_secs, **who.fields)
            elif lifetime.cancelled_caught:
                st.audit.emit("stream_closed", "max_stream_secs",
                              limit=limits.max_stream_secs, **who.fields)
                if not status:
                    if await refuse(send, 504, "timeout", "The request took too long.",
                                    timeout=limits.write_timeout_secs):
                        status = 504
                elif not finished:  # end the open stream cleanly, if it is read
                    await write(send, {"type": "http.response.body", "body": b"",
                                       "more_body": False}, limits.write_timeout_secs)
        except Exception:
            status = status or 500  # Starlette's error handler answers for us
            raise
        finally:
            st.metrics.requests[status] += 1
            if status == 401 and unaudited:
                st.audit.emit("auth_failure", unaudited, status=401, **who.fields)
            elif status == 403:
                st.audit.emit("auth_failure", "insufficient_scope", status=403, **who.fields)


class BodyLimit:
    """Buffer a request body up to the cap, then hand it to ``app``.

    It runs inside :class:`AbuseGuard`, whose ``send`` already bounds every
    write, so its own refusals don't add a deadline."""

    def __init__(self, app: ASGIApp, *, state: GuardState) -> None:
        self.app = app
        self.state = state

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        cap = self.state.limits.max_body_bytes
        if scope["type"] != "http" or scope.get("method") not in BODY_METHODS or not cap:
            await self.app(scope, receive, send)
            return
        st, who = self.state, caller_of(scope)
        chunks: list[bytes] = []
        size, complete, trailing = 0, False, None
        with anyio.move_on_after(st.limits.body_timeout_secs or float("inf")) as reading:
            while True:
                message = await receive()
                if message["type"] != "http.request":
                    trailing = message  # the client went away mid-body
                    break
                chunk = message.get("body", b"")
                size += len(chunk)
                if size > cap:
                    break
                chunks.append(chunk)
                if not message.get("more_body", False):
                    complete = True
                    break
        if reading.cancelled_caught or size > cap:
            slow = reading.cancelled_caught
            status = 408 if slow else 413
            st.audit.emit("payload_rejected", "body_timeout" if slow else "body_stream",
                          status=status, size=size, limit=cap, **who.fields)
            await refuse(send, status, "request_timeout" if slow else "payload_too_large",
                         "The request body took too long to arrive." if slow else
                         f"Request body is over the {cap} byte limit.")
            return

        replay: list[Message] = []
        if chunks or complete:
            replay.append({"type": "http.request", "body": b"".join(chunks),
                           "more_body": not complete})
        if trailing is not None:
            replay.append(trailing)

        async def replayed() -> Message:
            return replay.pop(0) if replay else await receive()

        await self.app(scope, replayed, send)
