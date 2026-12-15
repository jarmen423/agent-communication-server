"""Security audit log of the remote MCP endpoint: one JSON object per line.

Every refusal the endpoint makes (authentication, rate and stream limits,
body size, identity override, credential refusal) and every identity that
connects to or leaves NATS goes through :meth:`AuditLog.emit`. Each call
counts in the Prometheus counter ``mcp_remote_security_events_total``
(``metrics.py``) and writes one line. docs/AUDIT_LOG.md has the schema,
which hub-server shares.

What can appear in a line is fixed three ways, so no call site can leak a
credential:

- ``emit`` takes a closed set of keyword arguments; there is no ``**fields``;
- ``event`` and ``reason`` come from :data:`CATALOG` (anything else is
  recorded as ``other``), which also bounds the counter's label values;
- every string is truncated and passed through :func:`redact`, which blanks
  anything shaped like a JWT, a bearer header or an nkey seed.

Lines are rate limited per event (the counter is not), so a flood of
refusals can't fill a disk; the next line of that event carries the number
left out as ``suppressed``.
"""

from __future__ import annotations

import json
import logging
import logging.handlers
import os
import queue
import re
import sys
import time
from datetime import datetime, timezone
from typing import Any, Callable

from .limits import RateLimiter

SCHEMA_VERSION = 1
LOGGER_NAME = "mcp_remote.audit"

# event → the reasons it may carry. Closed: these are the label values of
# mcp_remote_security_events_total.
CATALOG: dict[str, tuple[str, ...]] = {
    "auth_failure": (
        "missing_token", "malformed_header", "malformed_token", "unknown_key",
        "invalid_signature", "expired", "not_yet_valid", "wrong_audience",
        "wrong_issuer", "invalid_claims", "invalid_identity", "insufficient_scope",
        "rejected"),
    "rate_limited": (
        "identity_rate", "ip_rate", "identity_streams", "ip_streams", "total_streams",
        "anon_streams"),
    "payload_rejected": ("content_length", "body_stream", "body_timeout"),
    "acl_denied": ("identity_override", "credentials_refused", "nats_permission"),
    "message_dropped": ("undecodable_inbox",),
    "stream_closed": ("max_stream_secs", "write_timeout"),
    "agent_joined": ("connected",),
    "agent_left": ("idle", "evicted", "shutdown"),
}
OUTCOMES = {"message_dropped": "dropped", "stream_closed": "closed",
            "agent_joined": "info", "agent_left": "info"}
OTHER = "other"

MAX_FIELD_CHARS = 256
_SECRETS = re.compile(
    r"eyJ[A-Za-z0-9_-]{8,}(?:\.[A-Za-z0-9_-]+){1,2}"  # a JWT, whole or truncated
    r"|(?i:bearer)\s+[A-Za-z0-9._~+/=-]{8,}"  # an Authorization header value
    r"|\bS[AOU][A-Z2-7]{40,}\b")  # an nkey seed
REDACTED = "[REDACTED]"


def redact(text: str) -> str:
    """``text`` with anything shaped like a credential replaced."""
    return _SECRETS.sub(REDACTED, text)


def _clean(value: Any) -> Any:
    if value is None or isinstance(value, (bool, int, float)):
        return value
    return redact(str(value)[:MAX_FIELD_CHARS])


class AuditLog:
    """Counts every security event and writes it as a JSON line."""

    def __init__(self, metrics: Any = None, *, component: str = "mcp-remote",
                 lines_per_sec: float = 20.0, burst: int = 100,
                 clock: Callable[[], float] = time.monotonic,
                 logger: logging.Logger | None = None) -> None:
        self.metrics = metrics
        self.component = component
        self._flood = RateLimiter(lines_per_sec, burst, max_keys=len(CATALOG) + 1,
                                  clock=clock)
        self._suppressed: dict[str, int] = {}
        self._log = logger or logging.getLogger(LOGGER_NAME)

    def emit(self, event: str, reason: str, *, identity: str | None = None,
             tenant: str | None = None, client_ip: str | None = None,
             client_id: str | None = None, method: str | None = None,
             path: str | None = None, status: int | None = None,
             tool: str | None = None, retry_after: int | None = None,
             limit: float | None = None, size: int | None = None,
             kid: str | None = None, detail: str | None = None) -> None:
        """Record one security event. Never raises into the request path."""
        if event not in CATALOG:
            event, reason = OTHER, OTHER
        elif reason not in CATALOG[event]:
            reason = OTHER
        if self.metrics is not None:
            self.metrics.security_events[(event, reason)] += 1
        if self._flood.take(event) > 0:
            self._suppressed[event] = self._suppressed.get(event, 0) + 1
            if self.metrics is not None:
                self.metrics.audit_suppressed += 1
            return
        record: dict[str, Any] = {
            "ts": datetime.now(timezone.utc).isoformat(timespec="milliseconds").replace(
                "+00:00", "Z"),
            "audit": SCHEMA_VERSION,
            "component": self.component,
            "event": event,
            "reason": reason,
            "outcome": OUTCOMES.get(event, "denied"),
        }
        fields = {"identity": identity, "tenant": tenant, "client_ip": client_ip,
                  "client_id": client_id, "method": method, "path": path,
                  "status": status, "tool": tool, "retry_after": retry_after,
                  "limit": limit, "size": size, "kid": kid, "detail": detail}
        record.update((k, _clean(v)) for k, v in fields.items() if v is not None)
        suppressed = self._suppressed.pop(event, 0)
        if suppressed:
            record["suppressed"] = suppressed
        try:
            self._log.info(json.dumps(record, ensure_ascii=False, separators=(",", ":")))
        except Exception:  # noqa: BLE001 - auditing must not fail a request
            if self.metrics is not None:
                self.metrics.audit_dropped += 1


class _PrivateFileHandler(logging.handlers.WatchedFileHandler):
    """Appends to a file that is created ``0600`` whatever the umask, and
    reopens it after logrotate moves it away."""

    def _open(self):  # noqa: ANN202 - logging's signature
        fd = os.open(self.baseFilename, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
        return os.fdopen(fd, "a", encoding="utf-8")


class _DroppingQueueHandler(logging.handlers.QueueHandler):
    """Hands lines to the writer thread; a full queue drops the line instead
    of blocking the event loop on a stalled disk or pipe."""

    def __init__(self, q: queue.Queue, on_drop: Callable[[], None]) -> None:
        super().__init__(q)
        self._on_drop = on_drop

    def enqueue(self, record: logging.LogRecord) -> None:
        try:
            self.queue.put_nowait(record)
        except queue.Full:
            self._on_drop()


_listener: logging.handlers.QueueListener | None = None


def configure_sink(dest: str, metrics: Any = None, *, queue_size: int = 10_000) -> None:
    """Send audit lines to ``dest``: ``stderr``, ``stdout``, ``off`` or a
    file path. Lines are written by a background thread, as bare JSON (no
    log prefix), and no longer reach the root logger."""
    close_sink()
    log = logging.getLogger(LOGGER_NAME)
    log.setLevel(logging.INFO)
    log.propagate = False
    for handler in list(log.handlers):
        log.removeHandler(handler)
    if dest == "off":
        log.addHandler(logging.NullHandler())
        return
    if dest in ("stderr", "stdout"):
        target: logging.Handler = logging.StreamHandler(getattr(sys, dest))
    else:
        target = _PrivateFileHandler(dest, encoding="utf-8")
    target.setFormatter(logging.Formatter("%(message)s"))

    def dropped() -> None:
        if metrics is not None:
            metrics.audit_dropped += 1

    global _listener
    q: queue.Queue = queue.Queue(maxsize=queue_size)
    log.addHandler(_DroppingQueueHandler(q, dropped))
    _listener = logging.handlers.QueueListener(q, target)
    _listener.start()


def close_sink() -> None:
    """Flush and stop the writer thread (idempotent)."""
    global _listener
    if _listener is not None:
        listener, _listener = _listener, None
        listener.stop()
        for handler in listener.handlers:
            handler.close()
