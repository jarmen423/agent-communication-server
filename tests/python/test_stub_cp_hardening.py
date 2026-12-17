"""DEV ONLY stub control plane hardening, in-process (no NATS):

- client-ID metadata document (CIMD) fetches are bounded: uncompressed,
  at most CIMD_MAX_BYTES read, one overall deadline, a bounded cache;
- an OAuth grant dies with the identity record it was issued for, even when
  a device later registers the revoked name.
"""
import asyncio
import json
import time
import zlib

import httpx
import pytest

from stub_control_plane import provider as provider_mod
from stub_control_plane.config import StubConfig
from stub_control_plane.provider import StubProvider
from stub_control_plane.store import Store
from stub_control_plane.tokens import TokenIssuer
from test_acs_devices import headers as device_headers
from test_acs_devices import login as device_login
from test_acs_devices import public
from test_stub_cp import CLAUDE, ISSUER, RESOURCE, SERVICE_KEY, login, make, tenant_keys

DOC_URL = "http://127.0.0.1:9/client.json"


def metadata_doc(url: str = DOC_URL) -> dict:
    return {"client_id": url, "client_name": "cimd", "redirect_uris": [CLAUDE],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"], "token_endpoint_auth_method": "none"}


@pytest.fixture
def cimd(monkeypatch):
    """``serve(handler)`` → a provider whose CIMD fetches ``handler``
    (request → httpx.Response) answers in-process."""
    real = httpx.AsyncClient
    current = {}
    monkeypatch.setattr(httpx, "AsyncClient", lambda **kw: real(
        transport=httpx.MockTransport(lambda request: current["handler"](request)), **kw))

    def serve(handler):
        current["handler"] = handler
        cfg = StubConfig(issuer=ISSUER, resources=[RESOURCE], tenant="T_A",
                         tenants={"T_A": tenant_keys()}, allow_http_cimd=True)
        return StubProvider(cfg, Store(), TokenIssuer(ISSUER))

    return serve


def _json_response(content, **headers) -> httpx.Response:
    return httpx.Response(200, headers={"Content-Type": "application/json", **headers},
                          content=content)


# ── 4. bounded CIMD fetches ──


@pytest.mark.asyncio
async def test_cimd_fetch_asks_for_identity_and_reads_a_chunked_document(cimd):
    body = json.dumps(metadata_doc()).encode()
    seen = {}

    async def chunks():
        for i in range(0, len(body), 16):
            yield body[i:i + 16]

    def handler(request):
        seen["accept-encoding"] = request.headers.get("accept-encoding")
        return _json_response(chunks())

    info = await cimd(handler).get_client(DOC_URL)
    assert info is not None and info.client_id == DOC_URL
    assert seen["accept-encoding"] == "identity"


@pytest.mark.asyncio
async def test_cimd_fetch_never_inflates_a_compressed_body(cimd):
    """A gzip bomb: 64 MiB of zeros in ~64 KiB on the wire. The old fetch
    read and inflated all of it before checking the size."""
    pulled = []

    async def bomb():
        z = zlib.compressobj(wbits=31)
        for _ in range(64):
            pulled.append(1)
            yield z.compress(bytes(1 << 20)) + z.flush(zlib.Z_SYNC_FLUSH)
        yield z.flush()

    provider = cimd(lambda request: _json_response(bomb(), **{"Content-Encoding": "gzip"}))
    assert await provider.get_client(DOC_URL) is None
    assert len(pulled) <= 1


@pytest.mark.asyncio
async def test_cimd_fetch_stops_reading_past_the_size_cap(cimd):
    pulled = []

    async def huge():  # 4 MiB
        for _ in range(64):
            pulled.append(1)
            yield b" " * 65536

    assert await cimd(lambda request: _json_response(huge())).get_client(DOC_URL) is None
    assert len(pulled) <= 2  # stopped just past 64 KiB


@pytest.mark.asyncio
async def test_cimd_fetch_has_one_overall_deadline(cimd, monkeypatch):
    """A byte every 0.1 s never trips a per-read timeout; the old fetch kept
    reading for as long as the server trickled."""
    monkeypatch.setattr(provider_mod, "CIMD_TIMEOUT", 0.5)

    async def trickle():
        for _ in range(100):
            await asyncio.sleep(0.1)
            yield b" "

    provider = cimd(lambda request: _json_response(trickle()))
    started = time.monotonic()
    assert await asyncio.wait_for(provider.get_client(DOC_URL), 5) is None
    assert time.monotonic() - started < 2


@pytest.mark.asyncio
async def test_cimd_cache_is_bounded(cimd, monkeypatch):
    monkeypatch.setattr(provider_mod, "CIMD_CACHE_MAX", 4)
    provider = cimd(lambda request: _json_response(
        json.dumps(metadata_doc(str(request.url))).encode()))
    urls = [f"http://127.0.0.1:9/c{n}.json" for n in range(10)]
    for url in urls:
        assert (await provider.get_client(url)).client_id == url
    assert len(provider._cimd) <= 4 and urls[-1] in provider._cimd


# ── 5. grants die with their identity record ──


def test_reused_name_does_not_revive_a_revoked_connectors_grants():
    """Names are unique among live identities only: once a connector
    identity is revoked, a device may register the same name. The
    connector's old access and refresh tokens must not act as it."""
    async def go():
        http, issuer, _, store = make()
        async with http:
            client, tok = await login(http)
            name = issuer.verify(tok["access_token"])["acs_identity"]
            store.identity("T_A", name).revoked = True
            device, pub = await device_login(http), public()
            reg = await http.post("/v1/device/identities", headers=device_headers(device),
                                  json={"identity": name, "public_key": pub})
            assert reg.status_code == 201, reg.text

            oauth = {"Authorization": f"Bearer {tok['access_token']}",
                     "X-ACS-Service-Key": SERVICE_KEY}
            creds = await http.post("/v1/credentials/nats", json={"public_key": public()},
                                    headers=oauth)
            assert creds.status_code in (401, 403), creds.text
            refresh = await http.post("/token", data={
                "grant_type": "refresh_token", "client_id": client["client_id"],
                "refresh_token": tok["refresh_token"]})
            assert refresh.status_code == 400, refresh.text
            own = await http.post("/v1/credentials/nats", headers=device_headers(device),
                                  json={"identity": name, "public_key": pub})
            assert own.status_code == 200, own.text
    asyncio.run(go())


def test_oauth_credentials_only_for_the_tokens_own_connector_identity():
    """Backstop in /v1/credentials/nats: even with a live grant, a token
    naming an identity that isn't its client's connector gets nothing."""
    async def go():
        http, issuer, _, store = make()
        async with http:
            _, tok = await login(http)
            claims = issuer.verify(tok["access_token"])
            device = await device_login(http)
            reg = await http.post("/v1/device/identities", headers=device_headers(device),
                                  json={"identity": "laptop-1", "public_key": public()})
            assert reg.status_code == 201, reg.text
            forged = issuer.mint(subject=claims["sub"], client_id=claims["client_id"],
                                 audience=RESOURCE, scopes=["acs:hub"], tenant="T_A",
                                 identity="laptop-1", ttl_secs=600, grant=claims["acs_grant"])
            resp = await http.post("/v1/credentials/nats", json={"public_key": public()},
                                   headers={"Authorization": f"Bearer {forged.token}",
                                            "X-ACS-Service-Key": SERVICE_KEY})
            assert resp.status_code == 403, resp.text
            ok = await http.post("/v1/credentials/nats", json={"public_key": public()},
                                 headers={"Authorization": f"Bearer {tok['access_token']}",
                                          "X-ACS-Service-Key": SERVICE_KEY})
            assert ok.status_code == 200, ok.text
    asyncio.run(go())
