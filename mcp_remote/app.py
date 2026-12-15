"""Starlette app of the remote MCP endpoint (resource server).

- ``POST /mcp`` (or the path of ``--resource-url``): MCP over streamable
  HTTP, **stateless** (no ``Mcp-Session-Id``; each request stands alone), so
  any replica behind a load balancer can serve any request.
- Unauthenticated → ``401`` with ``WWW-Authenticate: Bearer
  resource_metadata="…/.well-known/oauth-protected-resource/mcp"``.
- ``GET /.well-known/oauth-protected-resource[/mcp]``: RFC 9728 metadata
  naming the control plane as the authorization server.
- ``GET /healthz``.
- Abuse limits (``guard.py``): per-identity and per-IP token buckets,
  a request body cap and stream caps. Over a limit → ``429`` (``503`` when
  the whole process is full) with ``Retry-After``.

Every tool call runs inside ``hub_connection.bound(identity, …)`` with the
identity from the verified access token and that identity's own NATS
connection from the pool.

``app.state`` carries ``metrics`` (Prometheus counters, ``metrics.py``),
``audit`` (the security audit log, ``audit.py``) and ``guard``.
"""

from __future__ import annotations

import contextlib
import inspect
from typing import Any, AsyncIterator
from urllib.parse import urlparse

from mcp.server import Server
from mcp.server.auth.middleware.auth_context import AuthContextMiddleware
from mcp.server.auth.middleware.bearer_auth import (
    AuthenticatedUser,
    RequireAuthMiddleware,
)
from mcp.server.auth.routes import build_resource_metadata_url, create_protected_resource_routes
from mcp.server.streamable_http_manager import StreamableHTTPSessionManager
from mcp.server.transport_security import TransportSecuritySettings
from pydantic import AnyHttpUrl
from starlette.applications import Starlette
from starlette.middleware import Middleware
from starlette.middleware.authentication import AuthenticationMiddleware
from starlette.requests import Request
from starlette.responses import JSONResponse, Response
from starlette.routing import Route

import hub_connection as conn
from hub_app import build_server

from .audit import AuditLog
from .auth import AuditedBearerBackend, HubAccessToken, JwksTokenVerifier
from .guard import AbuseGuard, BodyLimit, GuardState
from .handlers import HANDLERS, current_state, current_token
from .limits import Limits
from .metrics import Metrics, serve_metrics
from .pool import NatsPool
from .tools import TOOLS

SCOPE = "acs:hub"
INSTRUCTIONS = (
    "ACS hub connector: delegate work to your agents and read their results. "
    "delegate returns a task_id at once; call get_task_result(task_id, worker) "
    "to get the result, now or in a later turn. read_inbox shows direct messages "
    "sent to you. Results are kept for 24 h and inbox messages for 7 days.")


def bind_from(pool: NatsPool, state: GuardState | None = None):
    @contextlib.asynccontextmanager
    async def bind(server: Server) -> AsyncIterator[HubAccessToken]:
        request = server.request_context.request
        user = request.scope.get("user") if request is not None else None
        if not isinstance(user, AuthenticatedUser) or not isinstance(
                user.access_token, HubAccessToken):
            raise PermissionError("unauthenticated tool call")
        tok = user.access_token

        async def get_nc() -> Any:
            return await pool.get(tok.tenant, tok.identity, tok.token)

        with conn.bound(tok.identity, get_nc):
            reset = current_token.set(tok)
            reset_state = current_state.set(state)
            try:
                yield tok
            finally:
                current_state.reset(reset_state)
                current_token.reset(reset)

    return bind


class _AsgiEndpoint:
    def __init__(self, manager: StreamableHTTPSessionManager) -> None:
        self.manager = manager

    async def __call__(self, scope, receive, send) -> None:
        await self.manager.handle_request(scope, receive, send)


def _sdk_body_limit(limits: Limits) -> dict[str, int]:
    """Newer SDKs cap the body themselves (4 MiB). Keep that cap in step
    with ours, so a larger ``max_body_bytes`` is honoured and a refusal
    always comes from ``BodyLimit`` (which audits it)."""
    params = inspect.signature(StreamableHTTPSessionManager.__init__).parameters
    if limits.max_body_bytes and "max_request_body_size" in params:
        return {"max_request_body_size": limits.max_body_bytes}
    return {}


def create_app(*, resource_url: str, issuer: str, nats_url: str, cp_url: str,
               service_key: str, jwks_url: str | None = None,
               limits: Limits | None = None, metrics_addr: str | None = None) -> Starlette:
    limits = limits or Limits()
    metrics = Metrics(tools=tuple(tool.name for tool in TOOLS))
    audit = AuditLog(metrics)
    guard = GuardState(limits, metrics, audit)
    pool = NatsPool(nats_url=nats_url, cp_url=cp_url, service_key=service_key, audit=audit)
    metrics.gauge("mcp_remote_identity_connections",
                  "Identities this process holds a NATS connection for.", lambda: len(pool))
    verifier = JwksTokenVerifier(issuer=issuer, resource=resource_url, jwks_url=jwks_url)
    server = build_server("acs-hub", TOOLS, HANDLERS, bind=bind_from(pool, guard),
                          indent=None, ensure_ascii=False, instructions=INSTRUCTIONS)
    manager = StreamableHTTPSessionManager(
        app=server, stateless=True, json_response=False,
        # Bearer tokens are never ambient browser credentials, so DNS
        # rebinding can't borrow them; Host/Origin checks would only break
        # tunnels and load balancers.
        security_settings=TransportSecuritySettings(enable_dns_rebinding_protection=False),
        **_sdk_body_limit(limits))

    resource = AnyHttpUrl(resource_url)
    metadata_url = build_resource_metadata_url(resource)
    mcp_path = urlparse(resource_url).path or "/"
    # The body is read only behind the auth check: an unauthenticated
    # client gets its 401 without the endpoint buffering anything.
    mcp_endpoint = RequireAuthMiddleware(
        BodyLimit(_AsgiEndpoint(manager), state=guard), [SCOPE], metadata_url)

    async def healthz(request: Request) -> Response:
        return JSONResponse({"ok": True})

    prm = create_protected_resource_routes(
        resource_url=resource, authorization_servers=[AnyHttpUrl(issuer)],
        scopes_supported=[SCOPE], resource_name="ACS hub")
    routes = [Route(mcp_path, endpoint=mcp_endpoint, methods=["GET", "POST", "DELETE"]),
              *prm, Route("/healthz", healthz, methods=["GET"])]
    # Some clients look for the metadata at the root as well.
    root_prm = "/.well-known/oauth-protected-resource"
    if all(getattr(r, "path", None) != root_prm for r in prm):
        routes.append(Route(root_prm, endpoint=prm[0].endpoint, methods=["GET", "OPTIONS"]))

    @contextlib.asynccontextmanager
    async def lifespan(app: Starlette) -> AsyncIterator[None]:
        scrape = await serve_metrics(metrics_addr, metrics) if metrics_addr else None
        app.state.metrics_server = scrape
        try:
            async with manager.run():
                try:
                    yield
                finally:
                    await pool.close()
        finally:
            if scrape is not None:
                scrape.close()
                await scrape.wait_closed()

    app = Starlette(
        routes=routes,
        middleware=[
            # Outermost first. The guard runs after the token is verified,
            # so it can tell an identity from an anonymous client.
            Middleware(AuthenticationMiddleware,
                       backend=AuditedBearerBackend(verifier, resource_server_url=resource)),
            Middleware(AuthContextMiddleware),
            Middleware(AbuseGuard, state=guard),
        ],
        lifespan=lifespan,
    )
    app.state.pool = pool
    app.state.verifier = verifier
    app.state.limits = limits
    app.state.metrics = metrics
    app.state.audit = audit
    app.state.guard = guard
    app.state.metrics_server = None
    return app
