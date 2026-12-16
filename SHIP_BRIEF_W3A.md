# Ship brief — W3A: enterprise hardening

Branch `feat/enterprise-hardening-20261215`, off `origin/main` (`b6f8073`), pushed, **not merged**.

- W3A wrote the branch up to `3839ce3`, then stopped at its model's usage cap (2026-12-15, ~20:13 UTC).
- W3A-FIX (2026-12-15) fixed every blocking finding of the independent review and wrote this brief.
- W3A-R2-FIX (2026-12-16) closed **R2**, the WS bridge lockout, and the cancel fallback of **R1**
  (§2.2, §2.3). The verification numbers in §4 are from that pass.

The review is `docs/reviews/ACS_INDEPENDENT_REVIEW_2026-12-15.md` on
`review/acs-wave1-independent-review-20261215`. Its verdict on this branch was FIX_FIRST.

## 0. Summary

Every FIX_FIRST item in the review's §4.6 is done:

- the §1.2 `subjects` import;
- M-1, stream slots pinned by clients that never read;
- A-10, PowerShell injection through `acs env`;
- this brief.

So are the four items the review asked for "in the same pass": M-2, M-3, A-11 and A-1. Each fix is
its own commit with a regression test. The M-1, M-2, M-3, A-10 and A-1 tests were also run against
the old code, where they fail. The Windows-only tests (A-11 and the real-PowerShell half of A-10)
passed on CI's Windows runner. Git merges the branch with `test/security-proptest-suite-20261215`
(W3C) and `feat/homepage-iter2-verified` with no conflicts, in any order. The merged tree now
**compiles as Git produces it**: the review's one-line fix-up is no longer needed. Local gates are
green: on this branch, fmt, clippy `-D warnings`, and the full Rust and Python suites under umask
0022 and 0077. On the merged tree, the same plus bound and durable modes. CI on `30a0c3d` is
green: `ci` run 49679989061 (`test`, `no-storage`, `client (macos-latest)`, `client
(windows-latest)`), `plugins` 49679989080 and `release` 49679988991. The run on the brief commit
`1ee4c8d` then failed once: W3A's npm-launcher test lost a startup race. `5de5467` fixes the
launcher (§2.1).

**Since then (W3A-R2-FIX):** the two P1 findings the review left for "the next security pass" in
W3C's scope are fixed here, each in its own commit with a regression test that fails on the old code:

- **R2**, the WS bridge lockout: 256 sockets that sent a blank line and half an upgrade request held
  every place on the bridge, with no token, for as long as the attacker liked. Now every connection
  the bridge has not answered yet has one deadline counted from its accept, is refused at the first
  byte that can't be a request head, and is one of at most 64; a flood evicts its own connections.
  Measured before and after in §2.2.
- **R1**, the cancel fallback: the orchestrator no longer sends a cancel for a dispatch it has no
  record of. This closes the bypass of fix #8 **together with W3C's `44ec069`**, which is on W3C's
  branch and not on this one (§2.3).

The branch still merges with W3C and the homepage branch with no conflicts, in any order, to one
tree, and that tree passes every gate (§4.2). To get there this branch now carries W3C's bridge
commit `4620904` as a cherry-pick (`e43be64`): the 256-connection cap and the old head timeout are
its lines, byte for byte, and R2 is fixed around them.

## 1. What the branch does

W3A's original eight commits, `cc4da87`..`3839ce3`, plus the Hermes link fix `9c4c38f` (a
cherry-pick, patch-identical to `52a2b2f` on the homepage branch):

| Area | What | Commit |
|---|---|---|
| Tests | Pass under umask 077 and with cargo 1.100's build layout (24 Rust tests failed on `main` because of the layout). Patch-identical to W3C's `7e4b9cd` and the homepage branch's `badae05`. | `cc4da87` |
| `mcp_remote` | Per-identity and per-IP token buckets, body cap (413/408), stream caps (429/503), a stream lifetime, a security audit log (JSON lines, 0600 file, flood-limited) and Prometheus metrics on their own listener | `533abb8` |
| Lint | `cargo clippy --all-targets -D warnings` clean (17 warnings fixed; patch-identical to `4abce70` on W3C) | `15f327d` |
| `hub-server` | Security audit log and counters (`nats_hub_security_events_total{event,reason}`) for every refusal and drop, and agent join/leave from presence. `--audit-log` | `c4b179b`, `3839ce3` |
| `acs` on Windows | Directory fsync, Credential Manager, `USERPROFILE`, `acs down` through `daemon.stop`, `acs env --shell powershell` | `6de926b` |
| Packaging | Windows release zip, npm and Homebrew dry runs with install smoke tests, umask-proof archives | `e25a17e` |
| `hub-worker` | Kills the command's whole process tree on Windows (Job Object) | `9f46031` |
| CI | `client-platforms` job (macOS, Windows): clippy, build, `cargo test -p acs -p nats-hub-client`; `clippy -D warnings` and `make test-umask` in the main job | `533abb8`, `e25a17e` |

## 2. Review findings fixed in this pass

| ID | Review severity | Fix | What changed | Regression test | Old code / new code |
|---|---|---|---|---|---|
| **§1.2** | BLOCKER (merge does not compile) | `2026202` | `state.rs` keeps `use crate::protocol::{subjects, …}` (byte-identical to `main`) and takes W3C's `fd81843` state.rs hunk (malformed `hub.pub` subjects are dropped) byte for byte, so `subjects` is used here too and clippy stays clean | W3C's `router::tests::malformed_send_subjects_are_never_legacy_sends` (arrives with W3C); this branch's 40 router unit tests pass | merged tree: E0433 ×2 / compiles, 0 warnings |
| **M-1** | High | `06d6d09` | Anonymous requests get their own pool (`--max-anon-streams`, 64), so `total_streams` (1024) counts verified identities only. Every anonymous answer sends `Connection: close`. Every write waits at most `--write-timeout-secs` (30 s), including the end-of-stream write at `max_stream_secs`; a stalled request is cancelled and its slot freed (`stream_closed`/`write_timeout`). | `tests/python/test_remote_mcp_slow_readers.py`: uvicorn on a real socket (TCP flow control, 4 KiB send buffer, 1 KiB client receive window) and in-process stalled `send` | 16 non-reading anonymous sockets from 2 IPs, then 16 signed-in calls: **16 × 503** / **16 × 200**. A signed-in identity that stops reading: its 4 slots held until `max_stream_secs` (or for good) / freed within the 2 s write timeout, sockets still open. A send that never returns: hangs / dropped after the write timeout. |
| **A-10** | Medium | `a74b3d4` | PowerShell values are printable ASCII only: printable runs in `'…'` (with `'` doubled), every other character `[char]0xNNNN`, joined with ` + `. `acs login` refuses a NATS URL that isn't one plain `nats`/`tls`/`ws`/`wss` URL with a host in `[A-Za-z0-9:/.\-_\[\]%?=&~]`. | `exec::powershell::tests::*`: a model of PowerShell's quote scanning (`'` and U+2018–U+201B) over each quote character, the review's attack, `O’Brien`, controls, astral characters and 20 000 random values; `exec::tests::*`; `tests/cli.rs::env_values_with_typographic_quotes_cannot_break_out_of_either_shell` (on Windows it pipes `acs env` into real PowerShell, the documented way) | `wss://h’; Start-Process calc; ’` ends the string / stays one value; the model shows the old quoting lets it out. Windows CI: passed in real PowerShell, the payload never ran |
| **M-2** | High (pre-existing) | `67ec4ff` | `connect_nats(env_auth=False)` takes no credential from the environment (TLS settings still); the pool uses it. Plugin copies re-synced. | `tests/python/test_remote_mcp_pool_env.py`: a fake NATS server records the CONNECT nats-py sends, with each kind of ambient credential set | CONNECT carried the creds file's JWT, `auth_token`, user/pass, or a signature from the ambient seed / only the identity's JWT, its own signature, `_INBOX.web-1` |
| **M-3** | Medium | `976e958` | No proxy is trusted unless `--forwarded-allow-ips` / `MCP_REMOTE_FORWARDED_ALLOW_IPS` names it (then uvicorn's `$FORWARDED_ALLOW_IPS` is never read). `*`, `0.0.0.0/0`, `::/0` and host names are refused at startup. Docs: only a proxy that appends or overwrites the header. | `tests/python/test_remote_mcp_client_ip.py`: a real `python -m mcp_remote` | 12 anonymous requests with forged `X-Forwarded-For`, burst 3: **12 × 401** (no limit) / **3 × 401 + 9 × 429** |
| **A-11** | Medium (Windows, custom `ACS_HOME`) | `9ff9ccd` | `platform::make_private`: 0700 on Unix; on Windows a protected DACL (user, SYSTEM, Administrators; inherited, nothing from the parent) set when the root's DACL isn't protected yet. FAT/exFAT refused. | `platform::acl::tests::*` (Windows only): a new directory is not protected; afterwards the root, what was inside before, and a file created after allow only those three SIDs; a second run changes nothing | passed on CI's `client (windows-latest)`; compile-checked locally (`x86_64-pc-windows-gnu`, clippy `-D warnings`) |
| **A-1** | Medium-Low | `7b7c6a5` | `on_wave_envelope` skips the router's own terminal refusal notice (from `hub-server`, `rejected`, `refused_sender: hub-orchestrator`) before the spoofing check | `orchestrator::inbound::tests::only_the_routers_refusal_of_our_dispatch_is_not_a_foreign_sender`; live `tests/audit_events.rs::a_refused_wave_dispatch_is_not_reported_as_spoofing` (manifest writer, accept policy) | the notice on a running wave's task channel: **2 alerts, one naming `hub-server`** / 1 alert (the control: `mallory`) |

How the old-code runs were done: the new tests were run against the W3A tip `3839ce3` (exported
tree), or with the one fix reverted in the working tree, then restored.

### 2.1 A flaky CI test, found on the way

CI run 49686703087 (`1ee4c8d`, the bound-identity step) failed
`test_packaging_launcher.py::test_sigterm_reaches_the_binary_and_its_death_by_signal_is_reported`:
status `-2` where it wants `4`. The same code had passed on `30a0c3d` and in every local run.

- **Cause:** the npm launcher (`packaging/npm/acs/lib/launch.js`, W3A's `e25a17e`) started the
  binary and only then installed its signal handlers. If node was descheduled between the two for
  longer than the binary took to print `ready`, the test's SIGINT to the process group found node
  with the default action, and node died of it.
- **Fix (`5de5467`):** the handlers are installed first. Node runs signal listeners from the event
  loop, so one fired by a signal sent while `spawn` runs still finds `child` set.
- **Test:** `test_signal_handling_is_in_place_before_the_binary_starts` runs the real `launch.js`
  with `child_process.spawn` stubbed and records the listeners in place when the binary would
  start. Before the fix there are none of the four; now there is one each. This check is
  deterministic; the race is not.

### 2.2 R2: the WS bridge lockout (W3A-R2-FIX)

**The finding** (review §3.3, "R2"). The bridge (`hub-server --ws-addr`) checks the token inside
the WebSocket upgrade. W3C's `4620904` gave it a cap of 256 connections and a 10 s timeout for the
request head, but the timeout took any `\r\n\r\n` as the end of the head. A request that *started*
with a blank line passed it at once and then sat in the handshake, which has no deadline of its own.
256 such sockets, with no token, held every place.

**Where it lived.** The review measured it on the merged tree. This branch alone (`22178ac`) had
neither the cap nor any deadline, which is worse in a different way: nothing was ever closed. Both
were measured before the fix, against real `hub-server` binaries with `--ws-token` and the
visualizer as static root:

| Build | Attack | Attack sockets the bridge still held at 1 s / 12 s / 25 s | A legitimate `GET /index.html` and `/ws?token=` upgrade meanwhile |
|---|---|---|---|
| `22178ac`, this branch before the pass | 256 × `\r\n\r\nGET /ws HTTP/1.1\r\nUpgrade: websocket\r\n`, held | 256 / 256 / 256 | 200 and 101: there was no cap to hit. Nothing was ever closed. |
| `22178ac`, hub-server under `ulimit -n 512` | 600 of the same | 434 accepted, **all still held after 14 min** | **both timed out (3 s)** until the attacker closed. The accept loop spun on `EMFILE`: 81.6 million log lines, 8.6 GB, in those 14 minutes. |
| `e43be64` = `22178ac` + W3C's `4620904`, what a merge would have shipped | 256 of the same | 256 / 256 / 256 | **reset or closed in 0.3–3.9 ms, every time**, until the attacker closed |
| `e43be64` | 256 × half a head (`GET /ws HTTP/1.1\r\nUpgrade: websocket\r\n`) | 256 / 0 / not measured | closed on arrival for 10 s, then served: a new batch every 10 s keeps the bridge shut |
| **this branch now** | 256 × `\r\n\r\nGET /ws …`, held | **0 / 0 / 0** (at 3 s / 12 s / 25 s) | **200 in 1.1–1.6 ms, 101 in 0.7–0.9 ms**, at 3 s, 12 s and 25 s |

The last row's first check is at 3 s, not 1 s. The bridge's listener has a backlog of 128, and in
a burst of more connects than that the kernel completes the rest only when it retries, a second
later. Until then they are not on the bridge at all. They are refused as they arrive: in a run
with 300 sockets none was left 1.5 s after the burst.

**The fix** (`259cc93`, `src/ws_bridge/admission.rs`, `admission/head.rs`). A connection is
*unfinished* from its accept until it is a session or has its static response. Until then:

1. **One deadline, counted from the accept:** 10 s for the request head and the upgrade, 60 s for a
   static response. Nothing restarts it. The handshake and every response write run under it.
2. **The request head is checked as it arrives**, on peeked bytes: `METHOD /target HTTP/1.x`,
   `name: value` lines and an empty line, each ending in `\r\n`. The first byte that can't be part
   of that is answered `400` and closed: a leading `\r`, `\n` or space, a bare `\n`, a control
   byte, a TLS hello, a target over 2048 bytes. No end within 16 KiB is `431`. Only a complete head
   reaches the routing code and the handshake, so neither waits for the client again.
3. **At most 64 unfinished connections.** One more closes another: the oldest of a peer address
   that holds more than 16 of them, else the oldest of all. A client that sends its request
   promptly always gets in; an address that floods the bridge evicts its own connections.
   Unfinished connections can take 64 of the 256 places. The rest can only be filled by sessions
   that passed the token check.
4. **Every exit gives the place back:** answered, refused, timed out, evicted, client gone, or
   closed by the 256 cap. The accept loop waits (at most 100 ms per eviction) for an evicted
   connection's task to end before it accepts the next one, so connections on their way out can't
   pile up under the cap.

Each connection the bridge gives up on is audited as `rate_limited`/`ws_handshake` with `detail`
`malformed`, `too_large`, `deadline` or `evicted`, and counted in `nats_hub_security_events_total`.

**The same attacks after the fix**, 300 sockets each, all held open by the attacker
(`e43be64` → this branch):

| What each socket sends | Held by the bridge at 5 s | Held at 12 s | Legitimate GET / WS at 5 s |
|---|---|---|---|
| one `\r\n`, then nothing | 256 → **0** | 0 → 0 | closed on arrival → **200 / 101** |
| eight `\r\n`, then half an upgrade | 256 → **0** | **256** → 0 | closed on arrival → **200 / 101** |
| `\n\n`, then a head with bare `\n` line ends | 256 → **0** | 0 → 0 | reset → **200 / 101** |
| a single space | 256 → **0** | 0 → 0 | closed on arrival → **200 / 101** |
| a TLS hello | not measured → **0** | not measured → 0 | not measured → **200 / 101** |
| nothing at all | 256 → 64 | 0 → 0 | closed on arrival → **200 / 101** |
| half a head, then nothing | not measured at 5 s (256 at 1 s) → 64 | 0 → 0 | closed on arrival (at 1 s) → **200 / 101** |
| a valid upgrade, one byte per second | 256 → 64 | 0 → 0 | closed on arrival → **200 / 101** |
| a 6 KB head with no end, then nothing | 256 → 64 | **256** → 0 | reset → **200 / 101** |

After the fix the 64 that remain at 5 s are the unfinished connections the bridge allows at
once. They are valid so far, they are gone at 10 s, and a legitimate client is served throughout.
(A complete request for `vendor/p5.min.js` from a client that never reads did not lock either
build on this box: 1 MB fits in the kernel's send buffer, so the write finishes. The regression
test uses 16 MiB, which does not fit.)

**Regression tests**

- `tests/ws_bridge_lockout.rs` (Linux; helpers in `tests/ws_bridge_support/`), an in-process
  bridge attacked over real sockets:
  - `a_blank_line_flood_cannot_lock_the_bridge`: the review's attack with 320 sockets, all held.
    A page and a live session are served while it runs. Every attacking socket is closed by the
    bridge (measured: 320 of 320, each answered `400`, within about 0.1 s). Then 256 sessions are
    opened to show that no place leaked, and a 257th is refused.
  - `slow_and_silent_clients_are_cut_off_at_one_deadline_and_lock_nobody_out`: 300 sockets that
    send nothing, half a head, or a valid upgrade one byte every 100 ms. All are closed at the
    deadline (1.5 s in the test: 300 of 300 after 1.54 s), and clients are served meanwhile.
  - `a_flood_from_one_address_evicts_its_own_connections_not_a_slow_client`: 192 held connections
    from `127.0.0.2` while a client at `127.0.0.1` has half its request in. The slow client is
    served.
  - `clients_that_never_read_a_static_response_are_cut_off_too`: a 16 MiB response to clients with
    a 4 KiB receive buffer that never read.
  - `malformed_and_oversized_heads_are_answered_and_closed_at_once`: one blank line, eight, bare
    `\n\n`, a single space, a TLS hello, a bare `\n` in a header, 17 KiB without an end. Each
    client stays connected and silent and is answered and closed. A 12 KiB head (cookies) is
    served, page and session.
  - `a_slow_but_honest_client_is_still_served`: a request in three pieces over 600 ms.
- Unit tests, `ws_bridge::admission::head::tests` (11) and `ws_bridge::admission::tests`
  (6): every prefix of a real browser head is "incomplete", never "wrong"; each kind of
  malformed start is refused at its first byte; the deadline doesn't move; eviction order and the
  per-address rule; a dropped ticket is off the books; the accept loop's wait and its bound.
- `tests/audit_events.rs`: a real hub-server writes the `ws_handshake` line and counts it.

**They fail before the fix.** The integration tests were run against the old bridge sources with a
shim for the one new API they call:

| Bridge sources | Result |
|---|---|
| `22178ac` | **6 of 6 fail.** `0/320 sockets closed by the bridge`; the slow sockets `0/300`; `0 of 192 flood sockets closed`. A lone blank line was answered `200 OK`. Even the request sent in pieces fails: the old code routed on the first piece. |
| `e43be64` (with W3C's cap and timeout) | **5 of 6 fail.** The one that passes is the request in pieces, the positive control. The first assertion to fail is the legitimate page during the flood: `Err("closed after 0 bytes")`. |
| this branch | 6 of 6 pass, also 10 runs in a row pinned to two cores with four busy loops beside them |

**Adversarial pass.** A separate agent attacked the fixed `hub-server` over raw sockets, with the
source in hand, in two rounds. Neither found a way around the lockout.

- Round 1: about 400 000 churned connections left descriptors and memory at their baseline. During
  a churn of 975 connections per second, 0 of 1 394 legitimate requests failed. No socket outlived
  its deadline: silent ones were closed at 10.00 s, byte-at-a-time ones at 10.02 s.
- Round 2, on the final build: one address flooding at 4 354 connections per second took all
  60 887 evictions itself, while a slow client at another address was served 12 times out of 12.
  Its limits are the ones listed below.

A second agent reviewed the diff and found no bypass. Its "must fix" was a race in the new test.
Its "should fix" items are in the commit: the per-address eviction rule, the bound on the accept
loop's wait, the target length, and a close that arrives with the rest of the head.

**What it does not bound** (also in `docs/SECURITY.md`):

- **Sessions.** They passed the token check and hold a place for as long as they like. Without a
  token (loopback only) any local process can open 256 of them.
- **A flood that no single address stands out in.** When no address holds more than 16
  unanswered connections, eviction is oldest-first for all. That is so on loopback, behind one
  reverse proxy, and when a flood is spread over many addresses. About 64 new connections within
  the time a slow client needs to send its request then cut that client off. Measured:
  - everything on one address: a client whose request arrives in two pieces 300 ms apart is
    served at 98 new connections per second, and 7 times out of 40 at 391 per second;
  - a flood spread over 64 addresses, one connection each: such a client was cut off at 315
    connections per second (12 of 12);
  - several addresses each kept at 17 connections, just under a client that has 20 unanswered
    connections of its own at once: that client is the heaviest then, and 20 of its 80 upgrades
    were reset. A browser opens six.

  A client that sends its request in one piece is answered within a millisecond or two and was
  not affected in any run, and neither was a download that its client reads.
- **The rate of connection attempts.** The bridge's listener has a backlog of 128. When more
  connections than that arrive faster than the bridge accepts them, the kernel completes the rest
  only when it retries, 1 s later, whoever the client is. That is where the rare 1 s connects in a
  flood come from (`TcpExtListenOverflows` rose by 1 400 to 2 000 in a 16 s flood of 1 800
  connections per second, and a few of about 500 legitimate requests took 1 s). They are served,
  not refused, and it is not the bridge holding anything. A flood of complete, valid requests is
  not limited at all.
- **The kernel's side of a closed connection.** When the bridge gives up on a client that never
  reads, the socket is closed and its descriptor freed at once, but the unsent bytes stay in the
  kernel until TCP gives up on the peer.
- **`peek_request_head` is still called.** It is W3C's, and this branch must not edit W3C's lines
  (§4.2). The head is complete by the time it runs, so it returns at once. Delete it, and
  `REQUEST_HEAD_TIMEOUT`, once both branches are on `main`.
- Routing still looks at the first 4 KiB only: an `Upgrade: websocket` header past that point is
  not seen unless the path is `/ws` (as before; the visualizer uses `/ws`).

### 2.3 R1: the cancel fallback (W3A-R2-FIX)

**The finding** (review §3.3, "R1": fix #8 can be bypassed). When a wave task ends while its worker
may still be running it, the orchestrator DMs the worker a cancel naming the `session_start` it
sent. With none recorded it fell back to the wave task id (`src/orchestrator/dispatch.rs:155-160`).
A wave's creator chooses its task ids, and dispatch ids are public on `channel.wave.>`. So a task
named after a victim's dispatch id, stored as `running` with a goal too large to send, made
`hub-orchestrator` cancel the victim's turn.

**Is it a surgical fix? Yes.** No worker registers a turn under a wave task id: the Python
workers, `hub-worker` and their aliases all use the `session_start` envelope id, so the fallback
never cancelled anything legitimate. It dates from `a6c1288`, the commit that introduced dispatch
ids. No existing test relied on it. Neither sibling branch touches `dispatch.rs`.

**The fix** (`02e58e6`). `release_task` sends a cancel only for a recorded dispatch id and logs
when there is none. `session_close` and closing the session record are unchanged.

**Regression test**, `tests/wave_cancel_fallback.rs`: the review's chain against a private
nats-server and hub-server. A wave is seeded with a `running` task named after a dispatch id, with
a 1.5 MB goal, and a normal task as the control. The wave is spawned with a 1 s timeout.

| | The planted task's worker gets | The control's worker gets |
|---|---|---|
| before | `session_close` **and** `{"action":"cancel","task_id":"6f1c2a4e-…"}`, the planted id: the test fails | a cancel naming its `session_start` |
| after | `session_close`, no cancel | the same |

**Exact status of R1.** The review listed three changes. This is the first.

- **Closed on the merged tree.** The other way to make the orchestrator name a foreign id is the
  original #8: a caller's `metadata.dispatch_ids` in `wave.create`. W3C's `44ec069` strips it, and
  `wave.create` is the only API writer of a wave's metadata. With both, the orchestrator can only
  name ids of envelopes it sent itself.
- **Not closed on this branch alone.** `44ec069` is not here. It can't be carried: it adds
  `tests/api_hostile_inputs.rs`, which W3C changes again later, and two branches adding one file
  with different contents is a conflict. On this branch a planted `metadata.dispatch_ids` still
  names the cancel, exactly as on `main`.
- **Not done, and not needed for R1 once both are merged:**
  - `wave.create_task` forcing `pending`. It would not be enough on its own anyway:
    `wave.update_task_status` on a pending wave writes `running` too.
  - Workers matching the cancel's `wave_id`/`session_id`. It would be a second layer in every
    worker (Python, `hub-worker`, third-party).

## 3. Commits over `main`

| Commit | Subject |
|---|---|
| `cc4da87` | tests: pass under umask 077 and with cargo 1.100's build layout |
| `533abb8` | mcp_remote: per-identity and per-IP limits, body and stream caps, audit log, metrics |
| `15f327d` | Fix the warnings `cargo clippy --all-targets -D warnings` reports |
| `c4b179b` | hub-server: security audit log, security counters, agent join/leave |
| `6de926b` | acs: make the connector work on Windows |
| `e25a17e` | Packaging: Windows release zip, npm and Homebrew dry runs, umask-proof archives |
| `9f46031` | hub-worker: kill the command's whole process tree on Windows too |
| `9c4c38f` | docs: point the Hermes MCP config link at the file's new location |
| `3839ce3` | audit: test the three reasons that had no test of their own (W3A's last push) |
| `06d6d09` | mcp_remote: clients that never read can't hold stream slots (review M-1) |
| `976e958` | mcp_remote: believe X-Forwarded-For only from named proxies (review M-3) |
| `67ec4ff` | mcp_remote: never connect to NATS with the process's own credentials (review M-2) |
| `a74b3d4` | acs env: PowerShell output no value can break out of (review A-10) |
| `9ff9ccd` | acs: keep ACS_HOME private on Windows too (review A-11) |
| `7b7c6a5` | orchestrator: the router's refusal notice is not a foreign sender (review A-1) |
| `2026202` | router: keep `subjects` in use in state.rs (review §1.2): W3C's fd81843 hunk |
| `30a0c3d` | docs: REMOTE_MCP.md, the stub's CIMD guard does block private ranges (review §4.5) |
| `1ee4c8d` | docs: SHIP_BRIEF_W3A.md (fixes, gates, combined merge, rollback) |
| `5de5467` | packaging/npm: set the launcher's signal handling before starting acs (§2.1) |
| `22178ac` | docs: SHIP_BRIEF_W3A.md records the CI run and the launcher fix |
| `e43be64` | security: WS bridge bounds unauthenticated connections (cherry-pick of W3C's `4620904`, unchanged: the cap and the head timeout R2 is fixed around) |
| `259cc93` | ws_bridge: unanswered connections can't lock the bridge (review R2) |
| `02e58e6` | orchestrator: cancel only a dispatch it recorded (review R1) |
| next | docs: SHIP_BRIEF_W3A.md, the R2 and R1 pass |

The commits from `06d6d09` to `22178ac` are W3A-FIX's pass. They add 9 Rust tests that run on
Linux and macOS, 2 more that run on Windows only, and 21 Python tests.

The commits from `e43be64` on are W3A-R2-FIX's pass. They add 25 Rust tests and no
Python tests: W3C's 1 with the cherry-pick, 23 for R2 (11 for the head check,
6 for the books, 6 integration tests) and 1 for R1 (plus its seeding helper, which shows
as 1 more ignored test).

## 4. Verification

Box: 4 cores, 7 GB, rustc/cargo 1.100.0, clippy 0.1.100, Python 3.12.3, nats-server from
`.tools/bin`. Every suite ran under `scripts/dev/with_stack.sh` (a private nats-server and
hub-server on random ports). `git status --porcelain` was empty before and after every run.

### 4.1 This branch

Every gate below ran on `02e58e6`, the tip before this brief. The commit after it changes only
this file, the wording of one paragraph of `docs/SECURITY.md` and one doc comment in
`src/audit/catalog.rs`. fmt, check and clippy were run again on it.

| Static gate | Result |
|---|---|
| `cargo fmt --all -- --check` | ✅ |
| `cargo check --locked` | ✅ |
| `cargo check --locked --workspace --all-targets --features tui` | ✅ 0 warnings |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✅ |
| `cargo clippy --workspace --all-targets --features tui -- -D warnings` | ✅ |
| `scripts/dev/sync_plugins.sh --check` | ✅ copies in sync |
| `make check-windows` (clippy for `x86_64-pc-windows-gnu`, `acs` and the client crate, `-D warnings`) | ✅ |
| `make check-no-storage` | ✅ |

| Suite | umask 0022 | umask 0077 | bound (`NATS_HUB_REQUIRE_BOUND=1`, umask 0077) | durable (`NATS_HUB_DURABLE=1`, umask 0077) |
|---|---|---|---|---|
| `with_stack.sh cargo test --workspace --features tui` | ✅ **562 passed, 0 failed**, 4 ignored (67 binaries, 202 s) | ✅ 562 / 0 / 4 (191 s) | ✅ 562 / 0 / 4 (198 s) | ✅ 562 / 0 / 4 (189 s) |
| `with_stack.sh .venv/bin/python -m pytest -q tests/python` | ✅ **713 passed, 0 failed**, 40 skipped (184 s) | ✅ 713 / 0 / 40 (187 s) | ✅ 714 / 0 / 39 (191 s) | ✅ 713 / 0 / 40 (241 s) |

The pass before this one had 537 Rust tests (3 ignored) and 713 Python tests. The difference is
this pass's 25 Rust tests and its one ignored seeding helper (§3). The bound run has one
Python skip fewer because one test runs only in bound mode.

The new bridge tests were also run 10 times in a row pinned to two cores with four busy loops
beside them, and the unit tests 20 times: no failure.

**Flood-test proof.** These are the lines the tests print on this branch:

- `test_remote_mcp_flood.py`, a live `python -m mcp_remote` process:

  ```
  flood (live process): abuser 17 x 200 + 383 x 429 of 400 (identity_rate 378, identity_streams 5);
  6 other identities 90/90 x 200; audit lines 111 + 272 suppressed; 1.29s
  ```

- `test_remote_mcp_abuse.py`, in process:

  ```
  flood (in process): abuser 21 x 200 + 279 x 429 of 300; 8 other identities 120/120 x 200; 0.72s
  ```

- The new slow-reader test then stresses the process-wide cap, which the review said these tests
  never did. All 16 slots are taken by real users while 16 non-reading sockets stay connected.

### 4.2 Combined dry-run merge (local, never pushed)

Built exactly as `git merge --no-ff` would, with no working-tree changes:

```bash
W3C=origin/test/security-proptest-suite-20261215   # 8eb93c8
HP=origin/feat/homepage-iter2-verified             # aac38fa
W3A=feat/enterprise-hardening-20261215             # 02e58e6
C1=$(git commit-tree $(git merge-tree --write-tree origin/main $W3C) -p origin/main -p $W3C -m w3c)
C2=$(git commit-tree $(git merge-tree --write-tree $C1 $HP) -p $C1 -p $HP -m homepage)
C3=$(git commit-tree $(git merge-tree --write-tree $C2 $W3A) -p $C2 -p $W3A -m w3a)
```

Result: `C3 = 35988a7` (tree `2a1384c5`), local only. Every gate below ran on a detached
checkout of it.

| Check | Result |
|---|---|
| `git merge-tree` of this branch with W3C, and with the homepage branch, in both directions | no conflicts |
| Merge orders W3C→homepage→W3A, W3A→W3C→homepage, homepage→W3A→W3C | the same tree, `2a1384c5`, every time |
| `src/ws_bridge/mod.rs` in the merge | this branch's file plus the five `#[allow]` lines of W3C's `4e5669a`. One copy of the cap, of `peek_request_head` and of its test: both sides added the same lines. |
| R1 in the merge | `dispatch.rs` without the fallback, and W3C's `strip_reserved_metadata` in `wave.create`: both halves (§2.3) |
| `cargo fmt --all -- --check` | ✅ |
| `cargo check --locked` and `cargo check --locked --workspace --all-targets --features tui` | ✅ ✅ 0 errors, 0 warnings, with no fix-up commit |
| `cargo clippy --workspace --all-targets -- -D warnings`, and with `--features tui` | ✅ ✅ |
| `scripts/dev/sync_plugins.sh --check` | ✅ |
| `make check-windows`, including W3C's new `acs` and client tests | ✅ |
| `make check-no-storage` | ✅ |

| Suite on `C3` | umask 0022 | umask 0077 | bound (`NATS_HUB_REQUIRE_BOUND=1`, umask 0077) | durable (`NATS_HUB_DURABLE=1`, umask 0077) |
|---|---|---|---|---|
| `with_stack.sh cargo test --workspace --features tui` | ✅ **643 passed, 0 failed**, 4 ignored (74 binaries, 286 s) | ✅ 643 / 0 / 4 (197 s) | ✅ 643 / 0 / 4 (201 s) | ✅ 643 / 0 / 4 (194 s) |
| `with_stack.sh pytest -q tests/python` | ✅ **778 passed, 0 failed**, 40 skipped (180 s) | ✅ 778 / 0 / 40 (180 s) | ✅ 779 / 0 / 39 (184 s) | ✅ 778 / 0 / 40 (210 s) |

The merged tree of the pass before had 619 Rust tests and, from `5de5467` on, 778 Python tests
(one more passes in bound mode). The Rust difference is this pass's 25 tests less W3C's
one bridge test, which the merge had already. The Python suite is unchanged.

### 4.3 Not run locally

- The operator-stack suites (`make test-remote-mcp`, `make test-acs`, operator mode): they need
  `nsc`. They run in CI's `test` job.
- Tests on Windows and macOS. Locally they were only compile-checked (`make check-windows`). They
  ran in CI: all green on `30a0c3d`:

  - `ci` run 49679989061, 41 min:
    - `test`: REUSE, fmt, build, clippy, the Rust and Python suites, umask 077, Playwright, bound,
      durable, the manifest suite, operator mode, the remote MCP e2e and the `acs` e2e;
    - `no-storage`;
    - `client (macos-latest)`;
    - `client (windows-latest)`. Its log shows both `platform::acl` tests and
      `env_values_with_typographic_quotes_cannot_break_out_of_either_shell` passing, including
      the real-PowerShell part.
  - `plugins` run 49679989080.
  - `release` run 49679988991 (publishing skipped, as it is not a tag):
    - four builds, `x86_64-pc-windows-msvc` included;
    - checksums;
    - the npm (`@agentmemorylabs/acs`) and Homebrew dry runs;
    - offline npm installs on macOS and Windows, and the Homebrew install on macOS.

  - On `1ee4c8d`, `ci` run 49686703087 failed in the bound-identity step on the launcher race of
    §2.1 (fixed in `5de5467`). Its other jobs and steps up to that point passed: `client`
    (macOS, Windows), `no-storage`, `plugins`, and REUSE, fmt, build, clippy and the default and
    umask-077 suites.

  - On `22178ac`, the tip before the R2 and R1 pass: `ci` run 49693575513, `plugins` 49693575552
    and `release` 49693575510, all green.
  - The R2 and R1 pass: the runs are those of this branch's tip. They start when it is pushed, so
    their numbers are in the hand-off report and in
    `gh run list --branch feat/enterprise-hardening-20261215`, not in this file. The new bridge
    tests and the R1 test run in the `test` job (Linux), in the default, umask-077, bound and
    durable steps.

  The combination with W3C has not run on CI: W3C's new `acs`/client tests have still only been
  compile-checked for Windows (§7).
- The Playwright visualizer smoke test, `reuse lint` and the release dry run: CI only.

## 5. Behaviour changes (release notes)

- `mcp_remote --max-total-streams` now counts **verified identities only**. Anonymous requests
  have their own cap, `--max-anon-streams` (`MCP_REMOTE_ANON_STREAMS`, default 64). The refusal
  reason is `rate_limited`/`anon_streams`, and the new gauge is
  `mcp_remote_active_anonymous_streams`.
- `mcp_remote` answers every request without a verified identity with `Connection: close`. That
  covers the `401`, the OAuth discovery document and refusals.
- `mcp_remote --write-timeout-secs` (`MCP_REMOTE_WRITE_TIMEOUT_SECS`, default 30 s): a response
  write the client doesn't take in time cancels the request. It is audited as
  `stream_closed`/`write_timeout`.
- **`mcp_remote` no longer believes `X-Forwarded-For` from loopback by default.** A deployment
  behind a proxy that needs the real client IP for the anonymous per-IP limit must name it with
  `--forwarded-allow-ips` (or `MCP_REMOTE_FORWARDED_ALLOW_IPS`). uvicorn's `$FORWARDED_ALLOW_IPS`
  is ignored. Signed-in requests are limited by identity, so they are not affected.
- `mcp_remote` never uses `NATS_*` credentials from its environment.
- `acs env --shell powershell` writes non-ASCII characters as `[char]0xNNNN` terms. ASCII values
  look exactly as before.
- `acs login` refuses a control plane whose NATS URL isn't one plain `nats`/`tls`/`ws`/`wss` URL
  (no userinfo, no list, no shell or terminal metacharacters).
- On Windows, `acs` makes its directory private on first use if its DACL isn't protected yet:
  you, SYSTEM and Administrators. It refuses a directory on a file system without ACLs.
- hub-server's router drops a send whose subject is neither `hub.pub.<id>.<channel>` nor
  `hub.send.<channel>` (W3C's `fd81843`). The router's subscriptions deliver no such subject.
- The wave orchestrator no longer raises `foreign_sender` for the router's own refusal notice.

From the R2 and R1 pass:

- **The WS bridge serves at most 256 connections** (W3C's cap, on this branch too now). Beyond
  that a new connection is closed at once.
- **A bridge connection has to finish in time, counted from its accept:** 10 s for the request
  head and the WebSocket upgrade, 60 s for a static response. Before, this branch had no limit.
  A client slower than about 18 KB/s can no longer load `vendor/p5.min.js` (1 MB).
- **The bridge answers a malformed request head with `400` and closes**, at the first wrong byte:
  a blank line or space before the request line, a bare `\n` line ending, a control byte, a
  target that doesn't start with `/` or is over 2048 bytes, a version other than `HTTP/1.0`/`1.1`,
  a lowercase method. Browsers, `curl`, `websockets` and tungstenite send none of these. A head
  over 16 KiB gets `431` (before, the bridge had no limit of its own).
- **At most 64 bridge connections may be unanswered at once.** One more closes another: the
  oldest of an address that holds more than 16, else the oldest of all.
- **A request that arrives in pieces is routed on its whole head.** Before, the bridge routed on
  whatever the first read returned, so `GET /index` + `.html …` was answered 404.
- A new audit reason, `rate_limited`/`ws_handshake`, and its series in
  `nats_hub_security_events_total` (`docs/AUDIT_LOG.md`). An idle spare connection of a browser
  is closed at 10 s and shows up there as `deadline`.
- New in `nats_hub::ws_bridge`: `WsBridgeLimits` and `serve_ws_bridge_with_limits`. hub-server
  runs with the defaults; there is no flag for them.
- **The wave orchestrator sends no cancel DM for a task it has no dispatch recorded for.** It logs
  `no dispatch recorded; no cancel DM` instead. `session_close` is still sent.

## 6. Not fixed here (from the review), in priority order

**P1, next security pass**

- **R1**: fixed here as far as this branch can (§2.3). The bypass is closed once W3C's `44ec069`
  is merged too. Until then a planted `metadata.dispatch_ids` still works on this branch, as on
  `main`.
- **R2**: fixed here (§2.2). What the fix does not bound is listed there: sessions, a flood from
  the same address as a slow client, the rate of complete requests.
- **R3**: query-API and attach replies go to any reply subject.
- **R4**: `TaskView` status and events from any sender.
- **M-5**: an expired token gets `429` from the IP bucket instead of `401`.
- **M-6**: the pool orphans connections, and refused identities leave entries behind.

**P2**

- R5–R8 and R13.
- A-2 to A-9: A-7 now includes W3C's two router drops, which count a metric (one of them not even
  that) but aren't audited. Its malformed-subject drop is the one this branch carries.
- A-12, A-13, A-15.
- M-7 to M-9.
- The smaller `mcp_remote` items in review §4.2:
  - a refused 413 spends a rate token;
  - the 504 isn't documented;
  - `0600` applies only to a new audit file;
  - `requirements.txt` allows `mcp>=1.19`, but stream-deadline cancellation is verified on 1.30
    only. The new write deadline cancels the same way.

**Also not fixed:**

- The bridge's limits are constants. `--ws-*` flags for them (deadlines, the 64, the 256) would
  be a small follow-up if an operator needs other values.
- The bridge's listener keeps its backlog of 128 (§2.2, what the fix does not bound). A larger
  one would take a burst of connects better; it needs the listener to be built by hand.
- Review §4.5: `acs exec`/`acs env` still pass `NATS_TLS_*` and `NATS_CA_FILE` through to the
  child. Stripping them would break hubs behind a private CA, since `acs` has no CA setting of
  its own. This needs an owner decision.
- `mcp_remote`, connection-level slowloris: a client that sends headers slowly or never finishes them holds a
  socket, not a stream slot. uvicorn has no header timeout; cap connections at the reverse proxy
  (REMOTE_MCP.md already says so).
- A client that keeps the send buffer of a connection full holds that connection until it goes
  away. Since this pass it no longer holds a slot. An ASGI app cannot abort uvicorn's transport.

**W3A's own devbox:** the review asks to check it for work left uncommitted after 18:36 UTC
(`git status`, `git stash list`) before its thread is closed. W3A-FIX ran on another box; the
checkout here had no stash and no local W3A branch. That check is still open.

## 7. Merge procedure

The review's order (§2) still applies: W3C, then homepage, then this branch. Any order gives the
same tree, and none needs a fix-up commit any more. The review's `sed` on `state.rs` is now a
no-op.

```bash
git fetch origin && git checkout main && git pull --ff-only
git merge --no-ff origin/test/security-proptest-suite-20261215 -m "Merge W3C: security fixes and property-based test suites"
git merge --no-ff origin/feat/homepage-iter2-verified -m "Merge homepage iteration 2 (rebased, audited)"
git merge --no-ff origin/feat/enterprise-hardening-20261215 -m "Merge W3A: enterprise hardening"
```

Better still, review §2 step 3: merge `main` (with W3C and homepage) into this branch first and
push it. CI then runs the combination, including W3C's new `acs`/client tests on macOS and
Windows, before it reaches `main`.

`e43be64` on this branch is W3C's `4620904` as a cherry-pick with the same patch. Git sees the
same change on both sides, so the merge has no conflict there, in either order. In
`src/ws_bridge/mod.rs` the merged file is this branch's file plus the five `#[allow]` lines W3C's
`4e5669a` puts on `mod ws`.

**After all three are on `main`,** two small cleanups (not needed for correctness):

- delete `peek_request_head`, its call in `handle_connection`, `REQUEST_HEAD_TIMEOUT` and the
  test `request_heads_must_arrive_in_time`: the admission code has waited for the head already;
- delete the `#[allow(clippy::result_large_err, clippy::manual_contains)]` on `mod ws`: this
  branch fixed both lints in `ws.rs`.

## 8. Rollback plan

- **Whole branch:** `git revert -m 1 <merge commit>` on `main`. No data migration is involved:
  no storage schema, wire format or credential format changes. The audit log, metrics, limits and
  flags are additive.
- **One fix:** every fix is one commit, so `git revert <sha>` works:
  - `06d6d09` M-1;
  - `976e958` M-3;
  - `67ec4ff` M-2;
  - `a74b3d4` A-10;
  - `9ff9ccd` A-11;
  - `7b7c6a5` A-1;
  - `5de5467`, the launcher race;
  - `259cc93` R2. The bridge is then back to W3C's cap and head timeout, with the lockout open.
    The audit reason `ws_handshake` goes with it;
  - `02e58e6` R1.

  Don't revert `2026202` once W3C is merged: it would take out the shared malformed-subject check
  and the `subjects` import that W3C's router code needs, and the build would break.

  Don't revert `e43be64` once W3C is merged either: it would take W3C's bridge cap out of `main`.
- **Without a deploy:**
  - `mcp_remote`'s new limits can be turned off with `0`:
    - `--max-anon-streams 0`;
    - `--write-timeout-secs 0`;
    - any other limit flag or its `MCP_REMOTE_*` variable.
  - A deployment that relied on the old loopback XFF trust sets
    `--forwarded-allow-ips 127.0.0.1`.
  - The bridge's new limits have no switch: rolling them back is `git revert 259cc93`. A bridge
    that only a trusted proxy can reach is not affected by them in practice: the proxy sends
    complete requests.
- **Windows `acs`:** if the private DACL gets in the way, `icacls <ACS_HOME> /reset /T` restores
  inherited permissions. acs re-applies them on the next run unless the directory's DACL is
  protected. Set a protected ACL of your own to keep yours.
