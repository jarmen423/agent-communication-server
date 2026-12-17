"""Access-token verification for the remote MCP endpoint (resource server).

Tokens are JWTs signed by the control plane (EdDSA, ``kid`` in the header)
and verified offline against its JWKS: issuer, audience (this endpoint's
resource URL, RFC 8707), expiry and the ``acs:hub`` scope. The tenant and
identity the call acts as come only from the verified ``acs_tenant`` /
``acs_identity`` claims. The JWKS is cached and refetched (at most every
30 s) when a token names an unknown key, so key rotation works.

Why a token was refused is kept for the audit log (``guard.py``) as one of
the ``auth_failure`` reasons of ``audit.CATALOG``. The client is told only
``invalid_token``; the reason and the token never go into a response.
"""

from __future__ import annotations

import asyncio
import contextvars
import logging
import time
from typing import Any

import httpx
import jwt
from jwt import PyJWK
from mcp.server.auth.middleware.bearer_auth import BearerAuthBackend
from mcp.server.auth.provider import AccessToken
from starlette.requests import HTTPConnection

import nats_connect

log = logging.getLogger("mcp_remote.auth")

TENANT_CLAIM = "acs_tenant"
IDENTITY_CLAIM = "acs_identity"
JWKS_MIN_REFRESH = 30.0
MAX_TOKEN_CHARS = 8192  # our tokens are ~600; nothing longer is parsed

# ASGI scope key holding why this request's credential was refused.
AUTH_FAILURE_KEY = "mcp_remote.auth_failure"

# (reason, kid) of the token the current task last refused.
_refused: contextvars.ContextVar[tuple[str, str | None] | None] = contextvars.ContextVar(
    "mcp_remote_refused", default=None)

# Most specific first: InvalidSignatureError is a DecodeError.
_JWT_REASONS: tuple[tuple[type[Exception], str], ...] = (
    (jwt.ExpiredSignatureError, "expired"),
    (jwt.ImmatureSignatureError, "not_yet_valid"),
    (jwt.InvalidIssuedAtError, "not_yet_valid"),
    (jwt.InvalidAudienceError, "wrong_audience"),
    (jwt.InvalidIssuerError, "wrong_issuer"),
    (jwt.MissingRequiredClaimError, "invalid_claims"),
    (jwt.InvalidSignatureError, "invalid_signature"),
)


def _refuse(reason: str, kid: str | None = None) -> None:
    _refused.set((reason, kid))
    return None


class HubAccessToken(AccessToken):
    tenant: str
    identity: str


class AuditedBearerBackend(BearerAuthBackend):
    """The SDK's bearer backend, recording why a credential was refused in
    the ASGI scope (``AUTH_FAILURE_KEY``) for the audit log."""

    async def authenticate(self, conn: HTTPConnection):  # noqa: ANN201 - SDK signature
        header = conn.headers.get("authorization")
        _refused.set(None)
        result = await super().authenticate(conn)
        if result is None:
            if not header:
                reason, kid = "missing_token", None
            elif not header.lower().startswith("bearer "):
                reason, kid = "malformed_header", None
            else:
                # None here: the SDK refused a token the verifier accepted
                # (expired within the verifier's leeway, or a resource mismatch).
                reason, kid = _refused.get() or ("rejected", None)
            conn.scope[AUTH_FAILURE_KEY] = reason
            if kid is not None:
                conn.scope[AUTH_FAILURE_KEY + ".kid"] = kid
        return result


class JwksTokenVerifier:
    def __init__(self, *, issuer: str, resource: str, jwks_url: str | None = None) -> None:
        self.issuer = issuer.rstrip("/")
        self.resource = resource
        self.jwks_url = jwks_url or f"{self.issuer}/.well-known/jwks.json"
        self._keys: dict[str, Any] = {}
        self._fetched_at = float("-inf")  # last fetch attempt (monotonic); none yet
        self._lock = asyncio.Lock()

    async def _refresh(self, force: bool) -> None:
        async with self._lock:
            if not force and self._keys:
                return
            # At most one attempt per JWKS_MIN_REFRESH, keys or not: while the
            # control plane is down or serves no keys, requests must not each
            # trigger a fetch.
            if time.monotonic() - self._fetched_at < JWKS_MIN_REFRESH:
                return
            self._fetched_at = time.monotonic()
            try:
                async with httpx.AsyncClient(timeout=5.0) as http:
                    resp = await http.get(self.jwks_url)
                resp.raise_for_status()
                self.load_jwks(resp.json())
            except (httpx.HTTPError, ValueError, jwt.PyJWTError) as e:
                log.warning("JWKS fetch from %s failed: %s", self.jwks_url, type(e).__name__)

    def load_jwks(self, doc: dict) -> None:
        """Replace the key set with the EdDSA keys of a JWKS document."""
        keys = {}
        for jwk in doc.get("keys", []):
            if jwk.get("kid") and jwk.get("alg") == "EdDSA":
                keys[jwk["kid"]] = PyJWK.from_dict(jwk).key
        self._keys = keys
        self._fetched_at = time.monotonic()

    async def _key(self, kid: str) -> Any | None:
        if kid not in self._keys:
            await self._refresh(force=bool(self._keys))
        return self._keys.get(kid)

    async def verify_token(self, token: str) -> HubAccessToken | None:
        if len(token) > MAX_TOKEN_CHARS:
            return _refuse("malformed_token")
        try:
            kid = jwt.get_unverified_header(token).get("kid")
        except jwt.PyJWTError:
            return _refuse("malformed_token")
        if not isinstance(kid, str):
            return _refuse("malformed_token")
        key = await self._key(kid)
        if key is None:
            return _refuse("unknown_key", kid)
        try:
            claims = jwt.decode(
                token, key, algorithms=["EdDSA"], issuer=self.issuer,
                audience=self.resource, leeway=5,
                options={"require": ["exp", "iat", "iss", "sub", "aud"]})
        except jwt.PyJWTError as e:
            return _refuse(next((reason for kind, reason in _JWT_REASONS
                                 if isinstance(e, kind)), "malformed_token"))
        scopes = str(claims.get("scope", "")).split()
        tenant, identity = claims.get(TENANT_CLAIM), claims.get(IDENTITY_CLAIM)
        if not isinstance(tenant, str) or not isinstance(identity, str):
            return _refuse("invalid_claims")
        try:
            nats_connect.validate_identity(identity)
        except ValueError:
            return _refuse("invalid_identity")
        # jwt.decode checked aud against this resource above.
        return HubAccessToken(
            token=token, client_id=str(claims.get("client_id", "")), scopes=scopes,
            expires_at=int(claims["exp"]),
            resource=self.resource,
            subject=str(claims["sub"]), claims={"iss": claims["iss"]},
            tenant=tenant, identity=identity)
