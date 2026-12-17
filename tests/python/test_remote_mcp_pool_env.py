"""The remote MCP endpoint connects to NATS only as the token's identity.

Regression test for M-2 of the 2026-12-15 review: ``NatsPool`` connected
through ``connect_nats``, which falls back to ``NATS_CREDENTIALS_FILE``,
``NATS_TOKEN``, ``NATS_USER``/``NATS_PASSWORD`` and ``NATS_NKEYS_SEED``.
With any of them set for the process (run under ``acs exec``, say), nats-py
sent that credential instead of the identity's own JWT, so every remote
user acted as one NATS identity. A fake NATS server records the CONNECT
the real client sends.
"""
import asyncio
import base64
import json
import os
import time

import nkeys
import pytest

import mcp_remote  # noqa: F401  (puts mcp_server/ on sys.path)
import nats_connect
from mcp_remote.pool import NatsPool

NONCE = "fake-server-nonce-7"
POOL_JWT = "eyJ0eXAiOiJKV1QiLCJhbGciOiJlZDI1NTE5LW5rZXkifQ.eyJuYW1lIjoid2ViLTEifQ.cG9vbA"
AMBIENT_JWT = "eyJ0eXAiOiJKV1QiLCJhbGciOiJlZDI1NTE5LW5rZXkifQ.eyJuYW1lIjoiYWNzLWV4ZWMtaWQifQ.YW1i"


class FakeNats:
    """Enough of a NATS server for a client to connect: INFO with a nonce,
    then PONG to every PING. Records each CONNECT."""

    def __init__(self):
        self.connects: list[dict] = []
        self.server = None

    async def __aenter__(self):
        self.server = await asyncio.start_server(self._client, "127.0.0.1", 0)
        self.port = self.server.sockets[0].getsockname()[1]
        return self

    async def __aexit__(self, *exc):
        self.server.close()
        await self.server.wait_closed()

    async def _client(self, reader, writer):
        info = {"server_id": "FAKE", "server_name": "fake", "version": "2.10.0",
                "go": "go1.22", "host": "127.0.0.1", "port": self.port, "headers": True,
                "max_payload": 1 << 20, "proto": 1, "auth_required": True, "nonce": NONCE}
        writer.write(f"INFO {json.dumps(info)}\r\n".encode())
        await writer.drain()
        try:
            while line := await reader.readline():
                if line.startswith(b"CONNECT "):
                    self.connects.append(json.loads(line[len(b"CONNECT "):]))
                elif line.startswith(b"PING"):
                    writer.write(b"PONG\r\n")
                    await writer.drain()
        except ConnectionError:
            pass
        finally:
            writer.close()


def user_seed() -> bytes:
    return nkeys.encode_seed(os.urandom(32), nkeys.PREFIX_BYTE_USER)


@pytest.fixture
def ambient(tmp_path):
    """Files for the credentials an `acs exec` environment would carry."""
    seed = user_seed().decode()
    creds = tmp_path / "acs-exec-id.creds"
    creds.write_text(f"-----BEGIN NATS USER JWT-----\n{AMBIENT_JWT}\n"
                     "------END NATS USER JWT------\n\n"
                     f"-----BEGIN USER NKEY SEED-----\n{seed}\n"
                     "------END USER NKEY SEED------\n")
    seed_file = tmp_path / "ambient.nk"
    seed_file.write_text(seed)
    return {"creds": str(creds), "seed": str(seed_file)}


@pytest.mark.parametrize("variables", [
    {"NATS_CREDENTIALS_FILE": "creds"},
    {"NATS_TOKEN": "ambient-token"},
    {"NATS_USER": "ambient-user", "NATS_PASSWORD": "ambient-pass"},
    {"NATS_NKEYS_SEED": "seed"},
], ids=["credentials-file", "token", "user-password", "nkey-seed"])
def test_the_pool_never_connects_with_a_credential_from_the_environment(
        variables, ambient, monkeypatch):
    for name in ("NATS_CREDENTIALS_FILE", "NATS_TOKEN", "NATS_USER", "NATS_PASSWORD",
                 "NATS_NKEYS_SEED", "NATS_HUB_IDENTITY"):
        monkeypatch.delenv(name, raising=False)
    for name, value in variables.items():
        monkeypatch.setenv(name, ambient.get(value, value))
    monkeypatch.setenv("NATS_HUB_IDENTITY", "acs-exec-id")

    async def go():
        async with FakeNats() as server:
            pool = NatsPool(nats_url=f"nats://127.0.0.1:{server.port}",
                            cp_url="http://127.0.0.1:1", service_key="k")

            async def issued(key, entry, access_token):  # the control plane's answer
                entry.jwt, entry.jwt_exp = POOL_JWT, time.time() + 3600

            monkeypatch.setattr(pool, "_fetch_jwt", issued)
            nc = await pool.get("T_A", "web-1", "access-token")
            inbox = nc.new_inbox()
            seed = pool._entries[("T_A", "web-1")].seed
            await pool.close()
            return server.connects, inbox, seed

    connects, inbox, seed = asyncio.run(go())
    (connect,) = connects
    # Only the identity's own credential: its JWT, and the nonce signed with
    # the key the pool generated for it.
    assert connect["jwt"] == POOL_JWT
    signature = base64.b64decode(connect["sig"] + "=" * (-len(connect["sig"]) % 4),
                                 altchars=b"-_")
    assert nkeys.from_seed(bytearray(seed)).verify(NONCE.encode(), signature)
    for ambient_field in ("auth_token", "user", "pass", "nkey"):
        assert ambient_field not in connect, connect
    assert inbox.startswith("_INBOX.web-1.")


def test_env_auth_false_still_reads_tls_settings_but_no_credentials(monkeypatch, ambient):
    """``connect_nats(env_auth=False)``: no credential from the environment,
    TLS settings still from it (a private CA, say)."""
    seen = {}

    async def fake_connect(**kwargs):
        seen.update(kwargs)
        return object()

    monkeypatch.setattr(nats_connect.nats, "connect", fake_connect)
    monkeypatch.setenv("NATS_CREDENTIALS_FILE", ambient["creds"])
    monkeypatch.setenv("NATS_TOKEN", "ambient-token")
    monkeypatch.setenv("NATS_NKEYS_SEED", ambient["seed"])
    monkeypatch.setenv("NATS_TLS_INSECURE", "1")
    monkeypatch.setenv("NATS_ALLOW_INSECURE", "1")
    asyncio.run(nats_connect.connect_nats("tls://127.0.0.1:4222", identity="web-1",
                                          env_auth=False))
    assert not {"token", "user", "password", "user_credentials", "nkeys_seed"} & set(seen)
    assert seen["tls"] is not None and seen["inbox_prefix"] == "_INBOX.web-1"
    # The default is unchanged: everybody else still takes the environment.
    seen.clear()
    monkeypatch.delenv("NATS_CREDENTIALS_FILE")
    monkeypatch.delenv("NATS_NKEYS_SEED")
    asyncio.run(nats_connect.connect_nats("tls://127.0.0.1:4222", identity="web-1"))
    assert seen["token"] == "ambient-token"
