"""Per-caller limits of the remote MCP endpoint: token buckets and stream caps.

Bookkeeping only: no I/O and no awaits, so a check and its update can't be
interleaved with another request on the event loop. ``guard.py`` applies
these to HTTP requests.

A caller is the **identity** of a verified access token (``tenant/identity``)
or, when there is none, the **client IP**. Chat platforms send every user's
calls from a few shared addresses, so an authenticated request is never
limited by its IP. Requests in flight are counted in two separate pools,
one for verified identities and one for everybody else, so anonymous
clients can never take the slots that signed-in users need.

Everything is per process. Replicas share no state, so behind a load
balancer the effective limit is at most ``replicas x limit`` (see
docs/REMOTE_MCP.md, "Abuse limits").
"""

from __future__ import annotations

import ipaddress
import math
import os
import time
from collections import OrderedDict
from dataclasses import dataclass, fields
from typing import Callable

ENV_PREFIX = "MCP_REMOTE_"


@dataclass(frozen=True)
class Limits:
    """Every limit of one endpoint process. ``0`` turns a limit off."""

    identity_rate: float = 10.0  # requests/second per identity, sustained
    identity_burst: int = 60  # requests an idle identity may send at once
    ip_rate: float = 5.0  # the same, per client IP without a verified identity
    ip_burst: int = 30
    max_body_bytes: int = 2 * 1024 * 1024  # one request body
    identity_streams: int = 16  # requests/SSE streams in flight per identity
    ip_streams: int = 8  # the same, per client IP without a verified identity
    total_streams: int = 1024  # in flight in this process, all verified identities
    anon_streams: int = 64  # in flight in this process, all callers without one
    max_stream_secs: float = 600.0  # longest one request/stream may stay open
    body_timeout_secs: float = 30.0  # longest a client may take to send a body
    write_timeout_secs: float = 30.0  # longest one response write may wait on the client
    max_keys: int = 100_000  # callers tracked per token-bucket table

    def __post_init__(self) -> None:
        for f in fields(self):
            value = getattr(self, f.name)
            if not math.isfinite(value) or value < 0:
                raise ValueError(f"{f.name} must be a finite number >= 0 (got {value!r})")
        for rate, burst in (("identity_rate", "identity_burst"), ("ip_rate", "ip_burst")):
            if getattr(self, rate) > 0 and getattr(self, burst) < 1:
                raise ValueError(f"{burst} must be at least 1 when {rate} is set")
        if self.max_keys < 1:
            raise ValueError("max_keys must be at least 1")

    @classmethod
    def from_env(cls, env: dict[str, str] | None = None) -> "Limits":
        """Defaults overridden by ``MCP_REMOTE_<FIELD>`` (e.g.
        ``MCP_REMOTE_IDENTITY_RATE=20``)."""
        env = os.environ if env is None else env
        values = {}
        for f in fields(cls):
            raw = env.get(ENV_PREFIX + f.name.upper(), "").strip()
            if raw:
                try:
                    values[f.name] = type(f.default)(raw)
                except ValueError:
                    raise ValueError(
                        f"{ENV_PREFIX}{f.name.upper()}={raw!r} is not a number") from None
        return cls(**values)


class RateLimiter:
    """One token bucket per caller: ``rate`` tokens a second up to ``burst``.

    At most ``max_keys`` callers are tracked. When a new one arrives at the
    cap the least recently seen is forgotten; a forgotten caller starts
    again with a full bucket. That only loosens the limit for a caller that
    more than ``max_keys`` others have been seen after.
    """

    def __init__(self, rate: float, burst: int, *, max_keys: int = 100_000,
                 clock: Callable[[], float] = time.monotonic) -> None:
        self.rate = float(rate)
        self.burst = float(burst)
        self.max_keys = max_keys
        self._clock = clock
        self._buckets: OrderedDict[str, list[float]] = OrderedDict()  # key → [tokens, at]

    @property
    def enabled(self) -> bool:
        return self.rate > 0

    def __len__(self) -> int:
        return len(self._buckets)

    def take(self, key: str) -> float:
        """Take one token for ``key``. Returns ``0.0`` when the request is
        allowed, otherwise the seconds until the next token."""
        if not self.enabled:
            return 0.0
        now = self._clock()
        bucket = self._buckets.get(key)
        if bucket is None:
            while len(self._buckets) >= self.max_keys:
                self._buckets.popitem(last=False)
            bucket = self._buckets[key] = [self.burst, now]
        else:
            self._buckets.move_to_end(key)
            bucket[0] = min(self.burst, bucket[0] + max(0.0, now - bucket[1]) * self.rate)
            bucket[1] = now
        if bucket[0] >= 1.0:
            bucket[0] -= 1.0
            return 0.0
        return (1.0 - bucket[0]) / self.rate


class StreamGate:
    """Requests in flight, per caller and in total."""

    def __init__(self, total: int) -> None:
        self.total = total
        self.active = 0
        self._per_key: dict[str, int] = {}

    def enter(self, key: str, per_key: int) -> str | None:
        """Admit one request for ``key``. Returns ``None`` when admitted,
        ``"caller"`` when ``key`` is at its own cap, or ``"total"`` when the
        process is. A caller over its own cap is told so even when the
        process is full too."""
        held = self._per_key.get(key, 0)
        if per_key > 0 and held >= per_key:
            return "caller"
        if self.total > 0 and self.active >= self.total:
            return "total"
        self._per_key[key] = held + 1
        self.active += 1
        return None

    def leave(self, key: str) -> None:
        held = self._per_key.get(key, 0)
        if held <= 1:
            self._per_key.pop(key, None)
        else:
            self._per_key[key] = held - 1
        if held:
            self.active -= 1

    def held(self, key: str) -> int:
        return self._per_key.get(key, 0)


def client_ip(host: str | None) -> str:
    """The rate-limit key for a client address.

    An IPv6 client is keyed by its /64: one subscriber usually holds a whole
    /64, so per-address buckets would be free to walk around. An unparsable
    or missing address is ``"unknown"`` (one shared bucket, never unlimited).
    """
    if not host:
        return "unknown"
    try:
        ip = ipaddress.ip_address(host.split("%", 1)[0])
    except ValueError:
        return "unknown"
    if ip.version == 6:
        if ip.ipv4_mapped is not None:
            return str(ip.ipv4_mapped)
        return f"{ipaddress.ip_network((ip, 64), strict=False).network_address}/64"
    return str(ip)


def retry_after(seconds: float) -> int:
    """``Retry-After`` delta-seconds (RFC 9110 §10.2.3): a whole number, at
    least 1, so a client that honours it is not refused again."""
    return max(1, math.ceil(seconds))
