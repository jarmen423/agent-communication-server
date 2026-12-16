# Security audit log and security counters

`hub-server` and the remote MCP endpoint (`mcp_remote/`) record every request
they refuse and every message they drop, and when an agent comes online or
goes silent. Each record is written two ways:

- a **JSON line** in the audit log, with who and what it was about;
- a **Prometheus counter**, one series per kind of event, with no
  per-caller labels.

Both components use the same line schema, so one pipeline can read both.

## Where the lines go

| | Flag | Env | Default |
|---|---|---|---|
| `hub-server` | `--audit-log DEST` | `NATS_HUB_AUDIT_LOG` | `stderr` |
| `mcp_remote` | `--audit-log DEST` | `MCP_REMOTE_AUDIT_LOG` | `stderr` |

`DEST` is `stderr`, `stdout`, `off`, or a file path. A file is appended to
and created with mode `0600` whatever the umask, because it names identities
and client addresses. It is reopened when the path stops pointing at the
open file, so `logrotate` can move it away without `copytruncate`.
`hub-server` refuses to start when it can't open the file.

On `stderr` the lines share the stream with the normal log. Audit lines are
the ones that start with `{"ts":`:

```bash
journalctl -u hub-server -o cat | grep '^{"ts":' | jq 'select(.event == "acl_denied")'
```

`off` stops the lines only. The counters are always on.

Lines are written by a separate thread behind a bounded queue, so a slow
disk or a blocked pipe never slows routing or request handling. If the queue
fills, lines are dropped and counted (`*_audit_dropped_total`).

## A line

```json
{"ts":"2026-12-15T16:48:03.549Z","audit":1,"component":"hub-server","event":"acl_denied","reason":"accept_policy","outcome":"denied","tenant":"T_A","identity":"bob","target":"alice-w","subject":"hub.pub.bob.chat","message_id":"5f0c…"}
```

| Field | Always | Meaning |
|---|---|---|
| `ts` | ✔ | UTC, RFC 3339, milliseconds |
| `audit` | ✔ | schema version, currently `1` |
| `component` | ✔ | `hub-server` or `mcp-remote` |
| `event` | ✔ | what happened (tables below) |
| `reason` | ✔ | why; a fixed set per event |
| `outcome` | ✔ | `denied`, `dropped`, `closed` or `info` |
| `tenant` | | hub-server: `--tenant`. mcp-remote: the token's tenant |
| `identity` | | who acted: the sender, the API caller, the agent |
| `target` | | who was acted on: the DM recipient, the lock holder |
| `subject`, `channel`, `message_id` | | hub-server: the NATS subject, the channel and `meta.id` |
| `op` | | hub-server: the query-API op, or the kind of history write |
| `client_ip` | | the WebSocket bridge peer, or the HTTP client (IPv6 as its /64) |
| `client_id`, `method`, `path`, `status`, `tool`, `retry_after`, `limit`, `size`, `kid` | | mcp-remote: the OAuth client, the request, the response status, the tool, the `Retry-After` sent, the limit that applied, a body size, the key id an unknown-key token named |
| `detail` | | a short explanation written by the component |
| `count` | | hub-server: how many things the event covers |
| `suppressed` | | lines of this event left out since the last one (see below) |

Unset fields are left out. Strings are cut at 256 characters and
JSON-escaped, so a value can't start a second line.

**What is never in a line:** message payloads, access tokens, the
`Authorization` header, the WebSocket bridge token (the request URL that
carries it is not logged), the service key, NATS credentials and seeds. The
fields a line can hold are fixed in code (`src/audit.rs` `Fields`,
`mcp_remote/audit.py` `emit`), and `mcp_remote` also blanks anything shaped
like a JWT, a bearer header or an nkey seed. `client_ip` is personal data in
some jurisdictions; give the audit log the retention you give access logs.

## Flood limit

An attacker who can cause refusals can cause audit lines. Each event may
write a burst of 100 lines and then 20 lines a second. Lines over that are
not written; the next line of that event carries how many were left out as
`suppressed`. The counters are never limited: `nats_hub_security_events_total`
and `mcp_remote_security_events_total` count every event, and
`*_audit_suppressed_total` counts the lines left out.

## hub-server events

Counter: `nats_hub_security_events_total{event,reason}`. Every series is
exported from zero, so a rule can tell "never happened" from "not exported".

| `event` | `reason` | When |
|---|---|---|
| `auth_failure` | `legacy_subject` | a send, registration or heartbeat on a legacy self-asserted subject while `--require-bound-identity` is on |
| | `legacy_api_subject` | a query-API call on `hub.api.<op>` while `--require-bound-identity` is on |
| | `invalid_api_identity` | a query-API subject whose identity token is not a valid identity |
| | `ws_token` | a WebSocket upgrade with a missing or wrong `?token=` |
| | `ws_origin` | a WebSocket upgrade from an `Origin` that is not allowed (`detail` = the origin) |
| `rate_limited` | `reply_lookup` | a sender used up its 20 stored-reply lookups per second; the DM is then refused |
| | `ws_handshake` | a WebSocket bridge connection the bridge closed before answering it. `detail` says why: `malformed` or `too_large` (the request head), `deadline` (not done in time, counted from the accept) or `evicted` (closed to make room for a newer connection). A browser's unused spare connection and a load balancer's TCP probe show up as `deadline` too. See `docs/SECURITY.md` |
| `acl_denied` | `accept_policy` | a DM the recipient's accept policy refuses (`docs/ACCEPT_POLICY.md`) |
| | `unknown_target` | a DM to an identity the manifest does not know |
| | `api_write_forbidden` | a query-API write to a wave, session, lock or backup the caller doesn't own |
| | `api_anonymous_write` | a query-API write from a legacy caller on a hub with `--api-admin` |
| | `api_not_visible` | a query-API read of a record the caller may not see (answered "not found") |
| | `manifest_forbidden` | a manifest op the caller may not run |
| | `lock_forbidden` | a lock renew or release by someone who doesn't hold it |
| | `foreign_sender` | a wave task result from an identity other than the task's worker |
| `message_dropped` | `undecodable` | an envelope, registration or heartbeat that is not valid JSON |
| | `invalid_message_id` | `meta.id` or `meta.reply_to` is not a valid message id |
| | `invalid_identity` | a bound subject or a legacy payload names an invalid identity |
| | `reserved_identity` | a legacy sender claiming a hub identity (`hub-server`, `hub-orchestrator`, …) |
| | `invalid_recipient` | `meta.to` is not a valid identity |
| | `oversize` | over the NATS payload limit once stamped (`count` = the limit) |
| | `replay` | a replay of a stored message arriving at the durable router |
| | `mirror_overflow` | a history write dropped because the storage queue was full (`op` = the kind of write). Routing was not affected |
| | `mirror_write_failed` | a history write the database refused |
| | `ws_lagged` | events a slow WebSocket bridge client did not get (`count`). The bus lost nothing |
| `agent_joined` | `registered` | an agent that was not online registered |
| | `heartbeat` | an agent that was not online sent a heartbeat |
| `agent_left` | `presence_timeout` | no registration or heartbeat for the agent liveness TTL |

**Presence.** The protocol has no "leave" message, so an agent has left when
it has been silent for `--agent-liveness-secs` (env
`NATS_HUB_AGENT_LIVENESS_SECS`, default 90; agents send a heartbeat every
30 s). `nats_hub_agents_online` is the number online now. After a restart the
agents the database saw within the TTL count as online without a join event.
Several `hub-server`s on one hub each track presence and each write the
events. Up to 100 000 agents are tracked.

The counters that existed before (`nats_hub_router_accept_refused_total`,
`nats_hub_router_invalid_message_id_total`,
`nats_hub_router_oversize_dropped_total`,
`natshub_storage_mirror_dropped_total`, `natshub_unbound_sends_total`) are
unchanged.

**Not in this log:** a client that fails to *connect* to NATS (wrong token,
expired or revoked credentials) and a publish or subscribe that NATS itself
denies. Those are refused by `nats-server` before hub-server sees anything,
and are in `nats-server`'s own log (`authentication error`,
`Permissions Violation`).

## mcp-remote events

Counter: `mcp_remote_security_events_total{event,reason}`, served by
`--metrics-addr` (below).

| `event` | `reason` | When |
|---|---|---|
| `auth_failure` | `missing_token` | a request to the MCP endpoint with no credential, answered `401`. Every connector starts this way, so this one is routine |
| | `malformed_header`, `malformed_token` | the `Authorization` header is not `Bearer …`, or the token is not a JWT |
| | `unknown_key` | signed with a key the control plane's JWKS doesn't have (`kid`) |
| | `invalid_signature`, `expired`, `not_yet_valid`, `wrong_audience`, `wrong_issuer`, `invalid_claims`, `invalid_identity` | the token failed that check. `expired` is routine: clients refresh on `401` |
| | `insufficient_scope` | a valid token without `acs:hub`, answered `403` |
| | `rejected` | the MCP SDK refused a token the verifier accepted |
| `rate_limited` | `identity_rate`, `ip_rate` | over the token bucket, answered `429` |
| | `identity_streams`, `ip_streams` | too many requests in flight for this caller, answered `429` |
| | `total_streams` | the process is at its stream limit for identities, answered `503` |
| | `anon_streams` | the process is at its limit for requests without an identity, answered `503`. Signed-in users are not affected |
| `payload_rejected` | `content_length`, `body_stream` | the body is over `--max-body-bytes`, answered `413` |
| | `body_timeout` | the body took longer than `--body-timeout-secs`, answered `408` |
| `acl_denied` | `identity_override` | a tool call named another identity in `from` |
| | `credentials_refused` | the control plane refused NATS credentials for this identity (revoked or suspended) |
| | `nats_permission` | `nats-server` denied a publish or subscribe of this identity |
| `message_dropped` | `undecodable_inbox` | an undecodable DM was acknowledged without being shown |
| `stream_closed` | `max_stream_secs` | a request or stream was open longer than `--max-stream-secs` |
| | `write_timeout` | the client took nothing for `--write-timeout-secs`: the request was cancelled and its slot freed |
| `agent_joined` | `connected` | the endpoint opened this identity's NATS connection |
| `agent_left` | `idle`, `evicted`, `shutdown` | it closed it: unused for 10 minutes, over the connection cap, or the process is stopping |

A credential that was offered and refused is always an `auth_failure`, even
when the request was then rate limited. The client is told only
`invalid_token`; the reason stays in the log.

The limits themselves are in [`REMOTE_MCP.md`](REMOTE_MCP.md#abuse-limits).

## Metrics endpoints

| | Flag | Serves |
|---|---|---|
| `hub-server` | `--metrics-addr HOST:PORT` | the router's counters and `nats_hub_security_events_total`, `nats_hub_agents_online`, `nats_hub_audit_suppressed_total`, `nats_hub_audit_dropped_total` |
| `mcp_remote` | `--metrics-addr HOST:PORT` | `mcp_remote_security_events_total`, `mcp_remote_http_requests_total{code}`, `mcp_remote_tool_calls_total{tool,outcome}`, `mcp_remote_active_streams`, `mcp_remote_active_anonymous_streams`, `mcp_remote_rate_limit_identities`, `mcp_remote_rate_limit_ips`, `mcp_remote_identity_connections`, and the two audit counters |

Neither endpoint has authentication, like any Prometheus target. Bind them
to loopback or a private interface; `mcp_remote` serves metrics on their own
listener, never on the public MCP port. Both answer only `GET` and `HEAD` on
`/metrics`, give up on a client that sends nothing within 5 seconds, and
serve at most 16 scrapes at once. The numbers are per process: scrape every
replica.

## Alerts worth having

```promql
# Somebody is guessing or replaying credentials.
sum(rate(mcp_remote_security_events_total{event="auth_failure",reason=~"invalid_signature|unknown_key|wrong_audience|wrong_issuer"}[5m])) > 1
sum(rate(nats_hub_security_events_total{event="auth_failure",reason=~"ws_token|ws_origin"}[5m])) > 0.2

# A caller is being throttled, or the endpoint is full.
sum(rate(mcp_remote_security_events_total{event="rate_limited"}[5m])) by (reason) > 5
# Somebody is holding or flooding the visualizer bridge with requests it never finishes.
sum(rate(nats_hub_security_events_total{event="rate_limited",reason="ws_handshake"}[5m])) > 1
increase(mcp_remote_security_events_total{event="rate_limited",reason="total_streams"}[5m]) > 0

# Clients are holding answers they don't read.
sum(rate(mcp_remote_security_events_total{event="stream_closed",reason="write_timeout"}[5m])) > 0.1

# History is being lost (routing is not).
increase(nats_hub_security_events_total{event="message_dropped",reason=~"mirror_overflow|mirror_write_failed"}[10m]) > 0

# The audit log itself is losing lines.
increase(nats_hub_audit_dropped_total[10m]) > 0 or increase(mcp_remote_audit_dropped_total[10m]) > 0
```

## Tests

- `src/audit/tests.rs`: the catalog, the line schema, escaping and
  truncation, the flood limit, the `0600` file and rotation.
- `tests/audit_events.rs`: a real `hub-server` with an audit file and
  `/metrics`. One event of each class is provoked and the counters are
  compared with the lines.
- `tests/audit_in_process.rs`: the query API and the lock service, with
  exact counts.
- `src/router/audit_tests.rs`: presence, reserved identities, history
  overflow and a history write the database refuses.
- `tests/wave_orchestrator.rs` (`foreign_sender`) and `tests/ws_bridge.rs`
  (`ws_lagged`), next to the behaviour they report. `tests/ws_bridge_lockout.rs`
  floods the bridge; `tests/audit_events.rs` checks its `ws_handshake` line.
- `tests/python/test_remote_mcp_audit.py`,
  `test_remote_mcp_limits.py`, `test_remote_mcp_flood.py`: the endpoint's
  events, that no credential reaches any log, and the counters under a
  flood.

Every reason in the hub-server catalog is provoked by at least one of these.
