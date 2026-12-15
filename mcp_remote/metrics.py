"""Prometheus metrics of the remote MCP endpoint.

Counters live in one :class:`Metrics` per app and are rendered by hand in
the text exposition format, like hub-server's (no client library). Labels
are bounded: HTTP status codes, the tool list, and the event/reason pairs of
``audit.CATALOG``. There are no per-identity or per-IP series.

The numbers are per process. They are served on their own listener
(``--metrics-addr``), never on the public MCP port.
"""

from __future__ import annotations

import asyncio
from collections import Counter
from typing import Callable

from .audit import CATALOG, OTHER

MAX_SCRAPES = 16  # concurrent connections to the metrics listener
READ_TIMEOUT = 5.0
MAX_REQUEST_LINES = 64


def _label(value: object) -> str:
    return str(value).replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")


class Metrics:
    def __init__(self, tools: tuple[str, ...] = ()) -> None:
        self.tools = frozenset(tools)
        self.requests: Counter[int] = Counter()  # HTTP status → responses
        self.security_events: Counter[tuple[str, str]] = Counter()  # (event, reason)
        self.tool_calls: Counter[tuple[str, str]] = Counter()  # (tool, ok|error)
        self.audit_suppressed = 0  # audit lines left out by the flood limit
        self.audit_dropped = 0  # audit lines lost to a full or failing sink
        self.gauges: dict[str, tuple[str, Callable[[], float]]] = {}

    def gauge(self, name: str, help_text: str, read: Callable[[], float]) -> None:
        self.gauges[name] = (help_text, read)

    def tool_call(self, tool: str, ok: bool) -> None:
        # A caller can ask for any tool name; only known ones become labels.
        name = tool if tool in self.tools else OTHER
        self.tool_calls[(name, "ok" if ok else "error")] += 1

    def render(self) -> str:
        out: list[str] = []

        def family(name: str, kind: str, help_text: str) -> None:
            out.append(f"# HELP {name} {help_text}")
            out.append(f"# TYPE {name} {kind}")

        family("mcp_remote_http_requests_total", "counter",
               "HTTP responses sent, by status code (0 = none was sent).")
        for code in sorted(self.requests):
            out.append(f'mcp_remote_http_requests_total{{code="{code}"}} {self.requests[code]}')

        family("mcp_remote_security_events_total", "counter",
               "Security audit events, by event and reason (docs/AUDIT_LOG.md).")
        # Every catalogued pair is exported from the start, so a rule can
        # tell "never happened" from "not exported".
        pairs = [(event, reason) for event, reasons in CATALOG.items() for reason in reasons]
        pairs += sorted(set(self.security_events) - set(pairs))
        for event, reason in pairs:
            out.append('mcp_remote_security_events_total{event="%s",reason="%s"} %d' % (
                _label(event), _label(reason), self.security_events[(event, reason)]))

        family("mcp_remote_tool_calls_total", "counter", "Tool calls, by tool and outcome.")
        for tool, outcome in sorted(self.tool_calls):
            out.append('mcp_remote_tool_calls_total{tool="%s",outcome="%s"} %d' % (
                _label(tool), outcome, self.tool_calls[(tool, outcome)]))

        family("mcp_remote_audit_suppressed_total", "counter",
               "Audit lines left out by the per-event flood limit (still counted above).")
        out.append(f"mcp_remote_audit_suppressed_total {self.audit_suppressed}")
        family("mcp_remote_audit_dropped_total", "counter",
               "Audit lines lost because the sink was full or failed.")
        out.append(f"mcp_remote_audit_dropped_total {self.audit_dropped}")

        for name in sorted(self.gauges):
            help_text, read = self.gauges[name]
            try:
                value = float(read())
            except Exception:  # noqa: BLE001 - one bad gauge must not break a scrape
                continue
            family(name, "gauge", help_text)
            out.append(f"{name} {value:g}")
        return "\n".join(out) + "\n"


def parse_addr(addr: str) -> tuple[str, int]:
    """``host:port`` (``[::1]:9401`` for IPv6) → ``(host, port)``."""
    host, sep, port = addr.rpartition(":")
    if not sep or not host or not port.isdigit() or not 0 <= int(port) <= 65535:
        raise ValueError(f"--metrics-addr must be host:port (got {addr!r})")
    return host.strip("[]"), int(port)


async def serve_metrics(addr: str, metrics: Metrics) -> asyncio.AbstractServer:
    """Serve ``GET /metrics`` on ``addr``. A slow or silent client is cut off
    after ``READ_TIMEOUT`` and at most ``MAX_SCRAPES`` connections are
    served at once, so the listener can't be used to tie the process up."""
    host, port = parse_addr(addr)
    slots = asyncio.Semaphore(MAX_SCRAPES)

    async def respond(writer: asyncio.StreamWriter, status: str, body: str,
                      extra: str = "") -> None:
        data = body.encode()
        writer.write((f"HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4; "
                      f"charset=utf-8\r\nContent-Length: {len(data)}\r\n{extra}"
                      "Connection: close\r\n\r\n").encode() + data)
        await writer.drain()

    async def handle(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            if slots.locked():
                await respond(writer, "503 Service Unavailable", "busy\n", "Retry-After: 1\r\n")
                return
            async with slots:
                line = await asyncio.wait_for(reader.readline(), READ_TIMEOUT)
                parts = line.decode("latin1").split()
                if len(parts) < 2:
                    if line:  # something was sent, but not a request line
                        await respond(writer, "400 Bad Request", "bad request\n")
                    return
                for _ in range(MAX_REQUEST_LINES):  # the rest of the header block
                    header = await asyncio.wait_for(reader.readline(), READ_TIMEOUT)
                    if header in (b"\r\n", b"\n", b""):
                        break
                if parts[0] not in ("GET", "HEAD"):
                    await respond(writer, "405 Method Not Allowed", "method not allowed\n",
                                  "Allow: GET, HEAD\r\n")
                elif parts[1].split("?", 1)[0] == "/metrics":
                    await respond(writer, "200 OK",
                                  "" if parts[0] == "HEAD" else metrics.render())
                else:
                    await respond(writer, "404 Not Found", "not found\n")
        except (asyncio.TimeoutError, ConnectionError, ValueError):
            pass  # a client that stalls, resets or overruns the line limit
        finally:
            writer.close()

    return await asyncio.start_server(handle, host, port, limit=8192)
