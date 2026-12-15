"""Run the remote MCP endpoint.

    .venv/bin/python -m mcp_remote --port 9400 \\
        --resource-url http://127.0.0.1:9400/mcp \\
        --issuer http://127.0.0.1:9300 --nats-url "$NATS_URL" \\
        --service-key-file /tmp/acs-dev/service.key

``--resource-url`` is the public URL clients use (the tunnel's https URL in
the demo); tokens must be issued for exactly that resource. Run as many
replicas as you like with the same arguments: they share no state.

Abuse limits, the audit log and metrics are described in docs/REMOTE_MCP.md
("Abuse limits") and docs/AUDIT_LOG.md. Every limit flag also reads
``MCP_REMOTE_<NAME>`` (``--rate-limit`` is ``MCP_REMOTE_IDENTITY_RATE``); the
flag wins, and ``0`` turns a limit off.

``X-Forwarded-For`` is ignored unless ``--forwarded-allow-ips`` names the
proxies allowed to set it; the client IP is otherwise the TCP peer's.
"""

from __future__ import annotations

import argparse
import dataclasses
import ipaddress
import logging
import os
import signal
import sys
from pathlib import Path

import uvicorn

from . import audit
from .app import create_app
from .limits import ENV_PREFIX, Limits
from .metrics import parse_addr

# flag → (Limits field, help)
LIMIT_FLAGS = {
    "--rate-limit": ("identity_rate", "requests/second per identity, sustained"),
    "--rate-burst": ("identity_burst", "requests an idle identity may send at once"),
    "--ip-rate-limit": ("ip_rate", "requests/second per client IP with no verified identity"),
    "--ip-rate-burst": ("ip_burst", "burst for a client IP with no verified identity"),
    "--max-body-bytes": ("max_body_bytes", "largest request body"),
    "--max-streams": ("identity_streams", "requests/SSE streams in flight per identity"),
    "--ip-max-streams": ("ip_streams", "requests in flight per client IP with no identity"),
    "--max-total-streams": ("total_streams",
                            "requests/SSE streams in flight, all verified identities"),
    "--max-anon-streams": ("anon_streams", "requests in flight, all callers with no identity"),
    "--max-stream-secs": ("max_stream_secs", "longest one request/stream may stay open"),
    "--body-timeout-secs": ("body_timeout_secs", "longest a client may take to send a body"),
    "--write-timeout-secs": ("write_timeout_secs",
                             "longest one response write may wait for the client to read"),
}
FORWARDED_ENV = ENV_PREFIX + "FORWARDED_ALLOW_IPS"


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(prog="mcp_remote", description=__doc__.split("\n")[0])
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, default=9400)
    p.add_argument("--resource-url", required=True,
                   help="public URL of the MCP endpoint (token audience)")
    p.add_argument("--issuer", required=True, help="authorization server (control plane) URL")
    p.add_argument("--cp-url", help="control plane URL for NATS credentials (default: --issuer)")
    p.add_argument("--jwks-url", help="default: <issuer>/.well-known/jwks.json")
    p.add_argument("--nats-url", default=os.environ.get("NATS_URL", "nats://127.0.0.1:4222"))
    p.add_argument("--service-key-file", required=True,
                   help="shared secret for the control plane's credential API")
    p.add_argument("--access-log", action="store_true")

    g = p.add_argument_group("abuse limits (0 = off; env MCP_REMOTE_<NAME>)")
    defaults = Limits()
    for flag, (name, text) in LIMIT_FLAGS.items():
        default = getattr(defaults, name)
        shown = f"{default:g}" if isinstance(default, float) else str(default)
        g.add_argument(flag, dest=name, type=type(default), default=None, metavar="N",
                       help=f"{text} (default {shown}; env {ENV_PREFIX}{name.upper()})")
    g.add_argument("--forwarded-allow-ips", default=None, metavar="IPS",
                   help="comma-separated addresses or networks of the proxies whose "
                        "X-Forwarded-For names the client IP. Only for a proxy that "
                        "appends or overwrites that header (default: none, the client "
                        f"IP is the TCP peer's; env {FORWARDED_ENV}). '*' is refused")

    o = p.add_argument_group("observability")
    o.add_argument("--audit-log", default=os.environ.get(ENV_PREFIX + "AUDIT_LOG", "stderr"),
                   metavar="DEST", help="security audit log as JSON lines: stderr (default), "
                                        "stdout, off, or a file path (created 0600)")
    o.add_argument("--metrics-addr", default=os.environ.get(ENV_PREFIX + "METRICS_ADDR"),
                   metavar="HOST:PORT", help="serve Prometheus /metrics here (default: off). "
                                             "Keep it off the public interface")
    args = p.parse_args(argv)
    try:
        args.limits = limits_from(args)
        # Only our own flag or variable: uvicorn's generic $FORWARDED_ALLOW_IPS
        # is often set by base images (to '*', even) for other apps.
        args.trusted_proxies = trusted_proxies(
            args.forwarded_allow_ips if args.forwarded_allow_ips is not None
            else os.environ.get(FORWARDED_ENV, ""))
        if args.metrics_addr:
            parse_addr(args.metrics_addr)
    except ValueError as e:
        p.error(str(e))
    return args


def limits_from(args: argparse.Namespace) -> Limits:
    """Defaults, then ``MCP_REMOTE_*``, then flags."""
    flags = {name: getattr(args, name) for name, _ in LIMIT_FLAGS.values()
             if getattr(args, name) is not None}
    return dataclasses.replace(Limits.from_env(), **flags)


def trusted_proxies(value: str) -> list[str]:
    """The proxies whose ``X-Forwarded-For`` is believed: IP addresses or
    networks, comma-separated. Anything that would trust every peer (``*``,
    ``0.0.0.0/0``) or isn't an address (uvicorn would keep it as a literal
    host name) is refused: a forged ``X-Forwarded-For`` would then give a
    client a fresh per-IP bucket with every request."""
    trusted = []
    for entry in (part.strip() for part in value.split(",")):
        if not entry:
            continue
        if entry == "*":
            raise ValueError("--forwarded-allow-ips '*' would let any client choose its own "
                             "IP; name the proxies' addresses")
        try:
            net = ipaddress.ip_network(entry, strict=False)
        except ValueError:
            raise ValueError(f"--forwarded-allow-ips: {entry!r} is not an IP address or "
                             "network") from None
        if net.prefixlen == 0:
            raise ValueError(f"--forwarded-allow-ips: {entry!r} would trust every address")
        # Normalized, as uvicorn parses networks strictly: 10.0.0.5/24 would
        # otherwise be a host name that never matches.
        trusted.append(str(net) if "/" in entry else str(ipaddress.ip_address(entry)))
    return trusted


def _exit_cleanly(signum: int, frame: object) -> None:
    raise SystemExit(0)


def main(argv: list[str] | None = None) -> None:
    args = parse_args(argv)
    logging.basicConfig(level=logging.INFO, format="[mcp-remote] %(message)s")
    # httpx logs every request URL at INFO; keep it quiet.
    logging.getLogger("httpx").setLevel(logging.WARNING)
    # The MCP SDK logs every request (and stateless "session" teardown) at INFO.
    logging.getLogger("mcp").setLevel(logging.WARNING)
    # sse-starlette logs every response chunk (tool results) at DEBUG.
    logging.getLogger("sse_starlette").setLevel(logging.WARNING)
    service_key = Path(args.service_key_file).read_text().strip()
    app = create_app(resource_url=args.resource_url, issuer=args.issuer,
                     nats_url=args.nats_url, cp_url=args.cp_url or args.issuer,
                     service_key=service_key, jwks_url=args.jwks_url,
                     limits=args.limits, metrics_addr=args.metrics_addr)
    audit.configure_sink(args.audit_log, app.state.metrics)
    lim = args.limits
    print(f"[mcp-remote] serving {args.resource_url} (issuer {args.issuer}, "
          f"NATS {args.nats_url})", file=sys.stderr)
    print(f"[mcp-remote] limits: identity {lim.identity_rate:g}/s burst {lim.identity_burst}, "
          f"ip {lim.ip_rate:g}/s burst {lim.ip_burst}, body {lim.max_body_bytes} B, streams "
          f"{lim.identity_streams}/identity {lim.ip_streams}/ip {lim.total_streams} identities "
          f"{lim.anon_streams} anonymous, write timeout {lim.write_timeout_secs:g}s; "
          f"audit log: {args.audit_log}; metrics: {args.metrics_addr or 'off'}",
          file=sys.stderr)
    proxies = args.trusted_proxies
    print("[mcp-remote] client IP: " + (
        f"X-Forwarded-For from {', '.join(proxies)}" if proxies
        else "the TCP peer (X-Forwarded-For ignored; no --forwarded-allow-ips)"),
        file=sys.stderr)
    # uvicorn stops gracefully on SIGTERM, then raises the signal again for
    # whatever handler was installed before it. The default one would end the
    # process there, before the audit log's writer thread is flushed.
    signal.signal(signal.SIGTERM, _exit_cleanly)
    try:
        # With no trusted proxy uvicorn installs no proxy-header middleware
        # at all, so neither X-Forwarded-For nor $FORWARDED_ALLOW_IPS applies.
        uvicorn.run(app, host=args.host, port=args.port, log_level="warning",
                    access_log=args.access_log, proxy_headers=bool(proxies),
                    forwarded_allow_ips=",".join(proxies) or None)
    finally:
        audit.close_sink()


if __name__ == "__main__":
    main()
