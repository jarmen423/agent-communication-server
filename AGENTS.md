# AGENTS.md — nats-hub

Guidance for AI agents (and humans) working on this codebase.

**Start here:** [`refocus-iteration-2.md`](refocus-iteration-2.md) has the
current iteration, the definition of done, the status board and write-scope
ownership (§6). The reply contract is in [`refocus.md`](refocus.md) §6.
[`CONTRIBUTING.md`](CONTRIBUTING.md) covers setup on any machine.

## Project Overview

**nats-hub** is a NATS-based message hub for agent-to-agent and human-to-agent
messaging. An orchestrator (a CLI, or an agent through the MCP plugin)
delegates tasks to workers (Claude Code, Codex, Cursor, Hermes, …) on any
machine, and gets results back under one reply contract. The Rust core is a Cargo workspace: `nats_hub_client` (Apache-2.0)
provides the transport, wire types, CLIs and TUI; `nats_hub` (BUSL-1.1)
provides the router, storage, query API and WebSocket bridge.
Workers, bridges and the MCP server are Python.

## Architecture

```
Agent ──hub.send.<channel>──▶ Router ──channel.<name>──▶ Subscribers
                                  │
                   meta.to set?   │
                   ├── yes → channel.inbox.<to>   (private DM)
                   └── no  → channel.<channel>     (broadcast)

Router ──bounded async mirror──▶ SurrealDB (history, agent registry, sessions, waves)
CLIs / MCP / TUI ──hub.api.<op> (request-reply)──▶ hub-server ──▶ SurrealDB
Browser ──ws://…/ws──▶ hub-server WS bridge ──▶ NATS (channel.>)
```

1. Agents publish to `hub.send.<channel>` via `HubClient`, a CLI, or the Python runtime.
2. The router (`ControlPlane`) subscribes to `hub.send.>` and routes each envelope:
   - `meta.to` set → `channel.inbox.<to>` (DM)
   - `meta.to` null → `channel.<channel>` (broadcast)
3. Subscribers listen on `channel.<name>` or `channel.inbox.<identity>`.
4. Registration goes to `hub.register`, heartbeats to `hub.presence`.
5. Every envelope is mirrored to SurrealDB through a bounded queue drained by one
   writer task (`router/mirror.rs`). This is off the hot path, and when the
   queue is full the router drops the write and counts it.
6. `hub-server` is the **only** process that opens the DB (RocksDB takes a
   single-writer lock). Everything else queries it over `hub.api.<op>`.

> **Changing in iteration 2 (T1):** identity-bound subjects
> (`hub.pub.<identity>.<channel>`, `hub.api.<identity>.<op>`, …) with the router
> overwriting `meta.from`. See `refocus-iteration-2.md` §4.1. The legacy
> subjects above keep working unless `--require-bound-identity` is set.

## Code Layout

```
Cargo.toml                   — workspace + BUSL-1.1 nats-hub server crate
crates/acs/                  — Apache-2.0 acs device CLI, credential daemon, MCP installer
crates/client/Cargo.toml      — Apache-2.0 nats-hub-client crate (no database)
crates/client/src/
├── lib.rs                   — public client API
├── protocol.rs              — Envelope, Meta, MessageKind, subjects
├── client.rs, client/       — HubClient, registry cache, replies, durable subscriptions
├── connect_opts.rs          — NATS auth/TLS/env options
├── query_api.rs             — API wire request/response and subject helpers
├── query_api_client.rs      — ApiClient (NATS request/reply)
├── storage/types.rs         — wire records and query/filter types; no backend
├── analytics.rs             — analytics query parameters and result records
├── delivery/                — attach client, headers, stream names, consumer names
├── events/                  — progress events, formatting and watch targets
├── wave/                    — pure validation and identifier helpers
├── tui/                     — hub-tui dashboard (feature tui)
└── bin/                     — every hub-* CLI except hub-server and hub-admin
src/
├── lib.rs                   — server modules + compatibility client re-exports
├── audit.rs, audit/         — security audit log (JSON lines) + nats_hub_security_events_total
├── router.rs, router/       — control plane, routing, bounded async mirror, presence (join/leave)
├── query_api.rs, query_api/ — dispatch, authz, handlers, scoped reads and stats
├── orchestrator/            — persisted wave state machine and worker orchestration
├── storage/                 — Storage trait, SurrealDB backend, retention, backup
├── analytics/               — Analytics trait, SurrealAnalytics, live metrics
├── delivery/                — stream/consumer setup, attach listener, replay rejection
├── wave/                    — merge gate + client validation/identifier re-exports
├── ws_bridge/               — authenticated WebSocket bridge and static server; admission (deadline, head check, cap) for unanswered connections
└── bin/                     — hub-server, hub-admin and its ACL helpers
```

Server modules re-export the moved client APIs, preserving `nats_hub::…`
imports. New integrations should depend directly on `nats-hub-client`.
Both crates share this checkout's `target/debug/` binary directory.


Python and JS (repo root):

```
worker_runtime.py          — shared worker runtime: one-shot tasks (reply contract) + stateful sessions
worker_events.py           — progress-event publishing helpers
worker_backends/origin_report.py — what workers report in meta.origin.reported (per channel, cleared after the terminal result)
worker_backends/           — backend types (see docs/WORKER_BACKENDS.md):
    headless_cli.py, presets.py   HeadlessCli (+ agy/hermes/grok/kilo/opencode presets)
    claude_code.py, codex_cli.py  Claude Code (`claude -p --output-format stream-json`), Codex (`codex exec --json`)
    acp_stdio.py, acp_agent.py, hermes_acp.py, grok_acp.py, opencode_acp.py   ACP over stdio
    acp_http.py, kilo_acp.py      ACP over streamable HTTP
    sdk_agent.py                  in-process SDK agents (Cursor)
    proc.py, supervision.py       subprocess / process-group plumbing
    model_catalog.py              provider-agnostic model catalog
*_worker.py                — one entrypoint per worker: claude, codex, cursor, hermes, hermes_acp, grok, grok_acp,
                             kilo, kilo_acp, opencode, opencode_acp, agy, echo (no LLM; used by tests and `make up`)
worker_supervisor.py       — spawn/stop workers on demand (visualizer "ensure worker")
remote_agent_adapter.py    — WebSocket-connected worker for remote machines
telegram_bridge.py, discord_bridge.py — human bridges (docs/BRIDGES.md)
email_plugin/              — EXPERIMENTAL: agent email addresses via Resend Inboxes, token-free gate (docs/EMAIL_PLUGIN.md)
nats_connect.py            — shared Python connect helper (token/user/creds/TLS; NATS_* env)
```

MCP server and plugins:

```
mcp_server/                — CANONICAL orchestrator MCP server (edit here)
    nats_hub_mcp.py            entrypoint; identity from NATS_HUB_IDENTITY
    hub_connection.py          connect, identity, wire helpers
    hub_tools.py, hub_query_tools.py   tool schemas
    hub_handlers.py, hub_queries.py    tool handlers
    hub_buffers.py, hub_primitives.py  subscriptions, buffers, reply-contract matcher
    hub_origin.py              what the MCP server reports (env, clientInfo, host session file)
    hooks/session_start.py, skills/nats-hub/SKILL.md
mcp_remote/                — hosted remote MCP endpoint (streamable HTTP + OAuth, stateless over JetStream; docs/REMOTE_MCP.md)
    guard.py, limits.py        per-identity / per-IP token buckets, body cap, stream caps (429 + Retry-After)
    audit.py, metrics.py       security audit log + Prometheus counters (docs/AUDIT_LOG.md)
stub_control_plane/        — DEV-ONLY OAuth authorization server + NATS credential minting for mcp_remote (and later `acs`)
claude-code-plugin/, codex-plugin/, hermes-plugin/   — generated copies: scripts/dev/sync_plugins.sh (--check in tests)
.claude-plugin/marketplace.json, .agents/plugins/    — marketplace manifests
```

Everything else:

```
visualizer/                — browser arcade visualizer (served by hub-server --static-dir)
scripts/dev/               — make-target helpers: setup, doctor, with_stack (throwaway stack), up, prune, sync_plugins
scripts/install_remote.sh  — install client CLIs from a GitHub release (sha256-verified) or source
scripts/dogfood_*.sh       — auth/TLS end-to-end dogfood scripts
packaging/remote/          — thin Python bundle for remote workers (FILES.txt + install.sh)
packaging/release/         — release asset packaging (used by .github/workflows/release.yml)
packaging/npm/             — @agentmemorylabs/acs: launcher (acs/), build.py, smoke.sh (dry run; docs/PACKAGING.md)
packaging/homebrew/, Formula/ — formula renderer (from SHA256SUMS) and the rendered Formula/acs.rb
deploy/systemd/, config/   — unit files, nats-server configs (prod example, TLS example)
LICENSE, LICENSING.md, REUSE.toml, LICENSES/ — licensed by path: Apache-2.0 client, BUSL-1.1 server
.github/workflows/         — ci.yml (every push; client crates also on macOS + Windows), release.yml (v* tags; dry runs)
docs/                      — living docs; docs/archive/ = finished plans and handoffs
```

## Key Types

- **`Envelope`**: the wire unit. `Meta` (id, from, to, channel, timestamp, kind, reply_to) plus a free-form JSON `payload`.
- **`Origin`** (`meta.origin`): message provenance. The router stamps the trusted fields (tenant, bound identity, owning user, device, agent client, owner kind) and discards client values; only `reported` (session, model, unverified) passes through. Trustworthy only with per-identity credentials and `--require-bound-identity`. See `docs/PROVENANCE.md`.
- **`IdentityManifest`** / **`ManifestRecord`**: who owns an identity, recorded by whoever provisions credentials. Cached in memory over `Storage`, ordered by `rev`, with tombstones. Written through the `manifest.*` API ops by the `--manifest-writer`; only a hub with no writer lets an API admin write (with a writer, admins can only read). One hub-server owns it.
- **`HubClient`**: wraps `async_nats::Client` and carries an `identity` that is stamped on every envelope. `connect()` reads auth from `NATS_*` env; `connect_with_opts()` takes `HubConnectOptions`. Methods: `send_message()`, `send_to()`, `send_reply()`, `subscribe_inbox()`, `subscribe_channel()`, `subscribe_subject()`, `subscribe_all()`, `start_session()`, `send_to_session()`, `close_session()`, `subscribe_session()`, `set_reported()`, `register()`, `heartbeat()`, `drain()`.
- **`ControlPlane`**: the router. Routes by `meta.to`, keeps the `AgentRegistry` and loads it from the DB on startup, and optionally mirrors to `Storage`.
- **`AgentRegistry`**: in-memory agent cache for hot-path queries (`find_by_capability()`, `find_alive()`, `touch()`, `deregister()`).
- **`Storage`**: persistence trait: agents, envelopes, threads (`get_thread[_bounded]`, `list_pending`), sessions, waves, `migrate()`, `ping()`. The default implementation is **`SurrealStorage`** (SurrealDB v2 embedded on RocksDB). It always sits behind the trait (the BSL safeguard for **SurrealDB's** license).
- **`ApiClient`**: request-reply client for `hub.api.<op>`: `agent.*`, `envelope.get`, `history.query`, `thread.*`, `session.*`, `wave.*`, `stats.*`.
- **`MetricsCollector`**: live counters and histograms behind `hub-server --metrics-addr`. It's always compiled, even in `no-storage`.
- **`audit`** (`nats_hub::audit`): every refusal and drop is one `audit::emit(Reason, Fields)`. That counts it in `nats_hub_security_events_total{event,reason}` and writes a JSON line to `--audit-log`. `Reason` is a closed enum and `Fields` a fixed struct. See `docs/AUDIT_LOG.md`.

## Build & Run

```bash
make setup     # nats-server → .tools/bin, Python venv → .venv (idempotent)
make doctor    # toolchain check with fix hints
make build     # all bins incl. hub-tui (auto-applies the BINDGEN fix; see CONTRIBUTING.md)
make test      # Rust + Python tests against an isolated nats-server + hub-server
make test-manifest # manifest writer + accept policy, bound and durable
make lint      # fmt --check + clippy
make up        # local stack: nats-server :4222, hub-server + visualizer :9191, echo-1/echo-2
```

Each checkout or worktree uses **its own `./target`**. Dependencies are shared
through kache or sccache when installed. Never point two worktrees at one
`CARGO_TARGET_DIR`. If you run `cargo` directly, first run
`source scripts/dev/lib.sh` (the compile-cache wrapper), then
`export BINDGEN_EXTRA_CLANG_ARGS="$(scripts/dev/bindgen_args.sh)"`, and keep
that value stable: changing it rebuilds RocksDB. `scripts/dev/with_stack.sh <cmd>`
wraps any command with a throwaway stack and exports `NATS_URL`.

Manual commands (against a running stack):

```bash
./target/debug/hub-server --db-path .tools/run/nats_hub.db --ws-addr 127.0.0.1:9191 --static-dir visualizer/

.venv/bin/python echo_worker.py   --identity echo-1
.venv/bin/python claude_worker.py --identity claude-1 --repo "$PWD"
.venv/bin/python codex_worker.py  --identity codex-1  --repo "$PWD"
.venv/bin/python hermes_acp_worker.py --identity hermes-acp-1

./target/debug/hub-delegate --to echo-1 --prompt "What is 2+2?" --verbose
./target/debug/hub-history --tail
./target/debug/hub-session create --worker claude-1 --from josh --prompt "Hello"
./target/debug/hub-wave create --goal "Refactor module" --from josh --tasks tasks.json
./target/debug/hub-watch --wave <wave-id>
```

## CLI Reference

| Command | Description |
|---|---|
| *every `hub-*` CLI* | `--nats-url` defaults to `$NATS_URL`, then `nats://127.0.0.1:4222`. The sender identity (`--from`, or `--identity` on `hub-worker`/`hub-register`) defaults to `$NATS_HUB_IDENTITY`. On hosted ACS run them under `acs exec <id> --`. |
| `acs login [--device-name NAME]`, `acs logout/status/up/down`, `acs tenant list/use <tenant>` | Device login (default server: hosted ACS, `https://acs.agentmemorylabs.com`; `--server`/`ACS_SERVER` for self-host and dev), status and per-identity credential renewal |
| `acs agent add <id> [--role R] [--provider CLIENT] --tenant <slug>`, `acs agent rm <id> [--tenant <slug>]`, `acs mcp install claude\|codex\|hermes`, `acs worker run <backend> --identity ID -- ARGS` | Manage device identities and connect local agents. `--provider` becomes `origin.agent`; `mcp install` sets it for an identity it adds (docs/ACS_CONNECTOR.md) |
| `acs env [--tenant SLUG] [--shell posix\|powershell] ID`, `acs exec [--tenant SLUG] ID -- CMD [ARGS…]` | Print `export` lines (PowerShell `$env:` lines on Windows) for, or run `CMD` with, that identity's `NATS_URL`, `NATS_CREDENTIALS_FILE`, `NATS_HUB_IDENTITY` and selected `ACS_TENANT` (other `NATS_*` auth vars stripped) |
| `hub-server [--db-path PATH] [--metrics-addr ADDR] [--audit-log DEST] [--agent-liveness-secs N] [--ws-addr ADDR --static-dir DIR] [--tenant LABEL] [--manifest-writer ID]` | Router + query API; optional Prometheus `/metrics` and WS bridge/visualizer; `--audit-log` is the security audit log (`stderr`, `stdout`, `off` or a file; `docs/AUDIT_LOG.md`); `--tenant` is stamped as `origin.tenant`, `--manifest-writer` may write the identity manifest (needs `--db-path`) |
| `hub-admin manifest put/remove/sync/get/list --as ID` | Drive the identity manifest as the writer. API admins can only `get`/`list` on a hub with a writer, and can use every subcommand on a hub without one (`--as` falls back to `NATS_HUB_IDENTITY`; `docs/PROVENANCE.md`) |
| `hub-publish --channel CH [--to AGENT] [--kind KIND] [--from ID] --message MSG` | Send a message (broadcast or DM) |
| `hub-observe [--channel CH]` | Watch messages (read-only, live) |
| `hub-interact [--from ID] --channel CH` | Interactive REPL |
| `hub-register [--identity ID] --capabilities CAP1,CAP2` | Register an agent |
| `hub-agents [--capability CAP] [--alive SECS] [--identity ID]` | List/search agents |
| `hub-worker [--identity ID] --execute CMD` | Universal worker: prompt on stdin → CMD → result |
| `hub-history [--channel CH] [--from ID] [--user U] [--agent A] [--model M] [--session S] [--json] [--verbose] [--tail]` | Query history. The provenance flags filter on `meta.origin` (`--model`/`--session` on self-reported values) and fail against a hub that does not apply them. The table's `ORIGIN` column shows the provenance label (`~` = self-reported) |
| `hub-delegate --to AGENT (--prompt MSG \| --prompt-file PATH \| --prompt -) [--from ID] [--timeout SECS] [--verbose] [--no-wait]` | Delegate a task on an isolated task channel. `--from` falls back to `orchestrator` when `NATS_HUB_IDENTITY` is unset. Only the result goes to stdout; logs go to stderr. Ctrl-C sends a cancel (§4.2) and a second Ctrl-C exits. Exit codes: 0 done, 1 worker error, 2 timeout, 3 channel closed, 4 cancelled, 5 refused by accept policy, 130 interrupted. |
| `hub-session create/send/close/list/status` | Stateful multi-turn sessions |
| `hub-watch [--session\|--wave\|--agent\|--channel\|--all]` | Watch structured progress events |
| `hub-wave create --goal G [--from ID] --tasks FILE`, `spawn/status/cancel/list` | Parallel wave orchestration |
| `hub-lock acquire/renew/release/list/get/wait` | Advisory file locks across agents (`docs/FILE_LOCKS.md`) |
| `hub-thread show/pending` | Reply chains and unanswered messages |
| `hub-stats [--since DUR] [--agent ID] [--top-channels N] [--json]` | Rates, latency, activity, hotspots, error rate |
| `hub-tui [--nats-url URL] [--refresh-secs N] [--alive-secs N] [--feed-cap N]` | Terminal dashboard (feature `tui`) |

Release tarballs contain all of these (see `docs/RELEASING.md`).

## Workers

`worker_runtime.py` plus a backend from `worker_backends/`. See
`docs/WORKER_BACKENDS.md` for the types (HeadlessCli, Claude Code, Codex,
AcpAgent over stdio, AcpHttp, SdkAgent) and which entrypoint uses which. The Rust
`hub-worker --execute` is the universal "any CLI" worker. Every worker
implements the reply contract (`refocus.md` §6): progress as `status`/`event`
on `channel.task.<id>`, then exactly one terminal
`{"status": "done"|"error", "task_id", "result", "error"}`.

**Human bridges:** `telegram_bridge.py` (reference) and `discord_bridge.py`
subscribe to `channel.inbox.<identity>`, forward NATS→human, and publish
human→NATS. They run standalone. See `docs/BRIDGES.md`.

## Distributed hub + auth

One central `nats-server` + `hub-server`. Remote machines join as NATS clients
over `wss://` (or `tls://`/`nats://` on a trusted network).

- Rust: `HubConnectOptions::from_env` (`NATS_TOKEN`, `NATS_USER`/`NATS_PASSWORD`, `NATS_CREDENTIALS_FILE`, `NATS_NKEY`, `NATS_REQUIRE_TLS`).
- Python: `nats_connect.py` (`--token`, `--user/--password`, `--ca-file`, `--credentials-file`, … with the same env fallback).
- Docs: `docs/SECURITY.md`, `docs/OPERATOR_HUB.md`, `docs/JOIN_HUB.md`, `docs/REMOTE_INSTALL.md`, `docs/REMOTE_AGENTS.md`.
- Deploy: `deploy/systemd/*`, `config/nats-server.prod.conf.example`. Dogfood: `scripts/dogfood_token_auth.sh`, `scripts/dogfood_wss_tls.sh`.
- Client install: `scripts/install_remote.sh` (release binaries, sha256-verified), `packaging/remote/install.sh` (Python worker bundle).

## Communication Patterns

- **Broadcast**: `send_message(channel, payload)`. No `meta.to`, so every subscriber sees it.
- **DM**: `send_to(agent, channel, payload)` sets `meta.to`, and the router delivers to `channel.inbox.<agent>`.
- **Reply**: `send_reply(&original, payload)`, a DM with `meta.reply_to` = the original's **message id**.
- **Task channel**: `hub-delegate`/MCP create `task.<uuid>`, subscribe first, then DM the worker `{prompt, task_channel}`.
- **Session**: `hub-session` creates `session.<uuid>` for multi-turn on `channel.session.<uuid>`.
- **Wave**: `hub-wave` creates `wave.<id>` + `wave.<id>.task.<task_id>`: parallel tasks with dependencies and a merge gate.
- **Events**: workers publish `MessageKind::Event` `{event_type, data}`. Watch them with `hub-watch`.

## Conventions

- **Accept policy**: a hub with a manifest writer gates every DM; unknown or removed targets fail closed. See `docs/ACCEPT_POLICY.md`.
- **Audit**: a new refusal or drop gets an `audit::emit` (Rust) or `AuditLog.emit` (`mcp_remote`) with a reason from the closed catalog, and a row in `docs/AUDIT_LOG.md`. Never put a payload, a token or a credential in an audit field.
- **File modes**: tests and packaging must pass under `umask 077` (`make test-umask`). `mkdir(mode=…)` is masked by the umask; use `chmod` when a mode matters.
- **Platforms**: `acs` and `crates/client` build and run on Linux, macOS and Windows. Keep Unix-only calls behind `#[cfg(unix)]` and put platform differences in `crates/acs/src/platform.rs`. `hub-server` is Unix only.
- **Identity**: set once at connect and stamped on every envelope. Never put it in payloads. The MCP server takes it from `NATS_HUB_IDENTITY`, never from tool arguments.
- **Wire format**: JSON `Envelope`s. Payloads are free-form JSON. `meta.origin` is optional and omits null fields, so read it with a default. Clients may send only `meta.origin.reported`.
- **Self-reported provenance**: clients fill `meta.origin.reported` only with values they actually know; leave a key out when unknown, and never fail a send or a hook over it. `NATS_HUB_REPORTED_SESSION`, `NATS_HUB_REPORTED_MODEL` and `NATS_HUB_REPORTED_MODEL_PROVIDER` work for every local client. Clients only trim values; the hub applies the caps. See `docs/PROVENANCE.md`.
- **Subjects**: `hub.send.<channel>` (publish), `channel.<name>` (broadcast), `channel.inbox.<identity>` (DM), `channel.task.<uuid>`, `channel.session.<uuid>`, `channel.wave.<id>[.task.<task_id>]`, `hub.api.<op>` (query API), `hub.register`, `hub.presence`.
- **Message kinds**: `message`, `control`, `human`, `status`, `event`.
- **Persistence**: only `hub-server` opens the DB; everything else uses the query API.
- **Async everywhere**: tokio + async-nats, `tokio::sync::Mutex`, `tokio::process::Command`. Python uses asyncio. No blocking calls.
- **File size**: keep files under ~400 LOC. Split into focused modules.
- **Tests that need NATS** read `NATS_URL` and never hard-code `:4222`.
- **Plugins**: edit `mcp_server/`, then run `scripts/dev/sync_plugins.sh`. Never edit the plugin copies.
- **Licensing**: by path (`LICENSING.md`, `REUSE.toml`). Client code is Apache-2.0 and server code BUSL-1.1. A new file under `src/` is BUSL-1.1; `crates/client/**` is Apache-2.0. Don't add per-file license headers.

## Testing

```bash
make test        # both suites
make test-rust   # = scripts/dev/with_stack.sh cargo test --workspace --features tui
make test-py     # = scripts/dev/with_stack.sh .venv/bin/python -m pytest -q tests/python
make test-umask  # Python suite + the acs crate under umask 077
make check-windows # clippy for x86_64-pc-windows-gnu (acs + client crate; needs mingw-w64)
```

`with_stack.sh` starts a private `nats-server` on a random port and a `hub-server`
with a temp DB, then exports `NATS_URL` and `NATS_HUB_TEST_STACK=1`. Without
it, NATS-dependent Rust tests skip and Python `live` tests are skipped.

At the time of writing (2026-12-15) there are about **530 Rust tests** and
about **690 Python tests**. CI (`.github/workflows/ci.yml`) runs fmt, clippy
(`-D warnings`), build, the full suite in three modes (default, `make test-bound`,
`make test-durable`), `make test-umask`, the client crates on macOS and
Windows, the `no-storage`/client-dependency check, `reuse lint`,
the operator-mode suite (tenant isolation, credential expiry), the remote MCP
e2e (`make test-remote-mcp`), the `acs` e2e (`make test-acs`) and the
visualizer Playwright smoke test on every push. `scripts/dogfood_hosted.sh`
runs the whole hosted flow locally.

| Rust integration file | Covers |
|---|---|
| `storage_surreal.rs`, `agent_registry.rs`, `threads.rs`, `sessions.rs`, `waves.rs` | Storage: envelopes, registry (DB + cache), threading, session/wave CRUD, wave validation |
| `inbox_routing.rs`, `task_channels.rs` | DM routing, reply correlation, task-channel isolation (live NATS) |
| `router_routing.rs`, `router_query_api.rs`, `router_stack.rs` | Routing decisions, query-API dispatch and limits, live hub-server checks |
| `e2e_delegation.rs` | Real `hub-delegate` ↔ `hub-worker`/Python worker round trips (reply contract) |
| `ws_bridge.rs` | Static-path traversal, Origin allowlist, WS token auth |
| `ws_bridge_lockout.rs` | Unanswered bridge connections: blank-line and slow-client floods, one deadline from accept, eviction, malformed and oversized heads (Linux) |
| `analytics.rs`, `metrics_tests.rs`, `events.rs`, `hub_connect_opts.rs` | Analytics, live metrics, event formatting, connect options |
| `manifest_ops.rs`, `provenance_live.rs` | Identity manifest API ops and their gate; `meta.origin` on broadcasts and DMs, history filters, the durable stored copy (live NATS) |
| `audit_events.rs`, `audit_in_process.rs` | Audit lines and `nats_hub_security_events_total` on a real hub-server (one event of each class, presence, replay); exact counts for query-API and lock denials |

Python (`tests/python/`): `test_runtime_contract.py` (reply contract),
`test_worker_{claude,codex,headless,acp,supervisor}.py` (fake-CLI backend
tests), `test_mcp_server.py` / `test_mcp_followups.py` (MCP server),
`test_smoke.py` (live echo round trip), `test_origin_live.py` (`meta.origin` as a
Python dict, live), `test_install_release.py` /
`test_licensing.py` (release installers, license map),
`test_remote_mcp_{limits,abuse,audit,flood}.py` (the remote endpoint's limits,
audit log and a flood against a live process) and
`test_packaging_{dist,launcher}.py` (archive modes, the npm packages and
launcher, the Homebrew formula). Fake CLIs live in `tests/python/fixtures/`.

## Feature Flags

| Flag | Description |
|---|---|
| server `default` (= `storage-surreal`) | SurrealDB persistence |
| server `storage-surreal` | SurrealDB on embedded RocksDB and `SurrealAnalytics` |
| server `no-storage` | Compatibility server library without persistence; metrics still available |
| client `tui` (forwarded by server) | ratatui + crossterm for `hub-tui` (off by default) |

The client has no default features or storage feature. All its CLIs, including
`hub-stats`, query the running server without linking its database. CI runs
`make check-no-storage` for all client targets and the server library.

## Common Tasks

- **Add a CLI**: add a file in `crates/client/src/bin/`, register it under `[[bin]]` in `crates/client/Cargo.toml` (server/admin tools stay in `src/bin/` and root `Cargo.toml`), and use `HubClient`/`ApiClient`. The release workflow picks up every `hub-*` binary automatically.
- **Add a message kind**: extend `MessageKind` in `crates/client/src/protocol.rs` (serde rename).
- **Add a query-API op**: add a handler in `src/query_api/handlers.rs` and dispatch it in `query_api.rs`; expose it through `ApiClient` callers.
- **Add a storage backend**: implement `Storage` in a new `src/storage/` module behind a feature flag.
- **Add a worker type**: add a backend in `worker_backends/` and a thin `<name>_worker.py`, plus fake-CLI tests in `tests/python/`. See `docs/WORKER_BACKENDS.md`.
- **Add an MCP tool**: add it to `mcp_server/` (schema + handler), then run `scripts/dev/sync_plugins.sh`.
- **Add a file to the remote bundle**: add it to `packaging/remote/FILES.txt`. `install.sh` and the release bundle both read that list.
- **Cut a release**: see `docs/RELEASING.md`.

## Documentation

- `README.md`: pitch, quick start, docs map
- `CONTRIBUTING.md`: dev setup, tests, conventions, troubleshooting
- `refocus-iteration-2.md` (current) and `refocus.md` (iteration 1, reply contract §6)
- `docs/WORKER_BACKENDS.md`: worker backend types and entrypoints
- `docs/ACCEPT_POLICY.md`: per-identity DM policy, refusals and worker checks
- `docs/SECURITY.md`, `docs/OPERATOR_HUB.md`, `docs/JOIN_HUB.md`, `docs/QUICK_START_REMOTE.md`: distributed hub + auth
- `docs/REMOTE_INSTALL.md`, `docs/REMOTE_AGENTS.md`: remote workers
- `docs/BRIDGES.md`: human bridges
- `docs/EMAIL_PLUGIN.md`: agent email addresses (experimental plugin; product decisions D1–D8, 2026-10-27)
- `docs/VISUALIZER.md`, `docs/THEMES.md`: browser visualizer (ES modules, offline, themes, Playwright smoke)
- `docs/PORTABILITY.md`: embedding, feature flags, Storage trait
- `docs/RELEASING.md`: release workflow, dry runs, install from release
- `docs/PRODUCT_VISION.md`, `docs/DATABASE_PLAN.md`: vision and persistence design
- `docs/HOSTED_PLAN.md`: hosted ACS (tenancy, auth, `acs` connector, phases)
- `docs/OPEN_DECISIONS.md`: owner decisions blocking the hosted beta (H-2/H-3)
- `docs/PROVENANCE.md`: message provenance (`meta.origin`) and the identity manifest
- `docs/DELIVERY.md`: durable delivery (JetStream, `--durable`)
- `docs/REMOTE_MCP.md`: remote MCP endpoint for web chat apps (claude.ai, ChatGPT, Grok) + dev stub control plane; abuse limits
- `docs/AUDIT_LOG.md`: security audit log and security counters (hub-server and the remote MCP endpoint)
- `docs/PACKAGING.md`: npm, Homebrew and Windows
- `docs/archive/`: finished phase plans and handoffs (historical; see its README)
- `LICENSING.md`: the license split by path (Apache-2.0 client, BUSL-1.1 server); `REUSE.toml` is the machine-readable map
