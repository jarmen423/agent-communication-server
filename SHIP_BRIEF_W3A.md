# Ship brief — W3A: enterprise hardening

Branch `feat/enterprise-hardening-20261215`, off `origin/main` (`b6f8073`), pushed, **not merged**.

- W3A wrote the branch up to `3839ce3`, then stopped at its model's usage cap (2026-12-15, ~20:13 UTC).
- W3A-FIX (2026-12-15) fixed every blocking finding of the independent review and wrote this brief.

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
| next | docs: SHIP_BRIEF_W3A.md records the CI run and the launcher fix |

The commits from `06d6d09` on are this pass. They add 9 Rust tests that run on Linux and macOS,
2 more that run on Windows only, and 21 Python tests.

## 4. Verification

Box: 4 cores, 7 GB, rustc/cargo 1.100.0, clippy 0.1.100, Python 3.12.3, nats-server from
`.tools/bin`. Every suite ran under `scripts/dev/with_stack.sh` (a private nats-server and
hub-server on random ports). `git status --porcelain` was empty before and after every run.

### 4.1 This branch

- The Rust suites ran on `2026202`. Later commits change no Rust code.
- The static checks ran again on `30a0c3d`, which changes one bullet of `docs/REMOTE_MCP.md`.
- The Python suites ran again on `5de5467`, the launcher fix.

| Gate | umask 0022 | umask 0077 |
|---|---|---|
| `cargo fmt --all -- --check` | ✅ | |
| `cargo check --locked --workspace --all-targets --features tui` | ✅ 0 warnings | |
| `cargo clippy --workspace --all-targets --features tui -- -D warnings` | ✅ | |
| `scripts/dev/sync_plugins.sh --check` | ✅ copies in sync | |
| `make check-windows` (clippy for `x86_64-pc-windows-gnu`, `-D warnings`) | ✅ | |
| `make check-no-storage` | ✅ | |
| `with_stack.sh cargo test --workspace --features tui` | ✅ **537 passed, 0 failed**, 3 ignored (65 binaries, 207 s) | ✅ 537 / 0 / 3 (171 s) |
| `with_stack.sh .venv/bin/python -m pytest -q tests/python` (on `5de5467`) | ✅ **713 passed, 0 failed**, 40 skipped (190 s) | ✅ 713 / 0 / 40 (176 s) |
| the same on `2026202`, before the launcher test was added | ✅ 712 passed, 0 failed, 40 skipped (179 s) | ✅ 712 / 0 / 40 (176 s) |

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
W3A=feat/enterprise-hardening-20261215             # 30a0c3d, then 5de5467
C1=$(git commit-tree $(git merge-tree --write-tree origin/main $W3C) -p origin/main -p $W3C -m w3c)
C2=$(git commit-tree $(git merge-tree --write-tree $C1 $HP) -p $C1 -p $HP -m homepage)
C3=$(git commit-tree $(git merge-tree --write-tree $C2 $W3A) -p $C2 -p $W3A -m w3a)
```

Result: `C3 = f19ee1c` (tree `833f7faa`) from `30a0c3d`, local only. Every gate below ran on it.
From `5de5467` the merge is `8c4629f` (tree `7717d178`). It differs only in `launch.js`, its test
and this brief, and its pytest under umask 0077 is **778 passed, 0 failed, 40 skipped**.

| Check | Result |
|---|---|
| `git merge-tree` of this branch with W3C, and with the homepage branch | no conflicts |
| Merge orders W3C→homepage→W3A, W3A→W3C→homepage, homepage→W3A→W3C | the same tree, `833f7faa`, every time |
| `src/router/state.rs` in the merge | `use crate::protocol::{subjects, valid_identity, Envelope};`, one copy of the malformed-subject check, and W3C's `is_literal_subject` check |
| `cargo check --locked --workspace --all-targets --features tui` | ✅ 0 errors, 0 warnings. The review's E0433 ×2 is gone, with no fix-up commit. |
| `cargo fmt --all -- --check` | ✅ |
| `cargo clippy --workspace --all-targets --features tui -- -D warnings` | ✅ |
| `scripts/dev/sync_plugins.sh --check` | ✅ |
| `make check-windows`, including W3C's new `acs` and client tests | ✅ |
| `make check-no-storage` | ✅ |

| Suite on `C3` | umask 0022 | umask 0077 | bound (`NATS_HUB_REQUIRE_BOUND=1`, umask 0077) | durable (`NATS_HUB_DURABLE=1`, umask 0077) |
|---|---|---|---|---|
| `with_stack.sh cargo test --workspace --features tui` | ✅ **619 passed, 0 failed**, 3 ignored (72 binaries) | ✅ 619 / 0 / 3 | ✅ 619 / 0 / 3 | ✅ 619 / 0 / 3 |
| `with_stack.sh pytest -q tests/python` | ✅ **777 passed, 0 failed**, 40 skipped | ✅ 777 / 0 / 40 | ✅ 778 / 0 / 39 | ✅ 777 / 0 / 40 |

The review's combined tree had 610 Rust and 757 Python tests. The difference is exactly this
pass's new tests: +9 Rust, +20 Python. The bound run has one skip fewer because one test runs
only in bound mode, the same as in the review.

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

## 6. Not fixed here (from the review), in priority order

**P1, next security pass**

- **R1**, W3C scope: the #8 cancel bypass.
- **R2**, W3C scope: the WS bridge deadline can be skipped and the 256-connection cap locks the
  bridge. Needs one deadline from accept to the end of the upgrade or response.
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

- Review §4.5: `acs exec`/`acs env` still pass `NATS_TLS_*` and `NATS_CA_FILE` through to the
  child. Stripping them would break hubs behind a private CA, since `acs` has no CA setting of
  its own. This needs an owner decision.
- Connection-level slowloris: a client that sends headers slowly or never finishes them holds a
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
  - `5de5467`, the launcher race.

  Don't revert `2026202` once W3C is merged: it would take out the shared malformed-subject check
  and the `subjects` import that W3C's router code needs, and the build would break.
- **Without a deploy:**
  - `mcp_remote`'s new limits can be turned off with `0`:
    - `--max-anon-streams 0`;
    - `--write-timeout-secs 0`;
    - any other limit flag or its `MCP_REMOTE_*` variable.
  - A deployment that relied on the old loopback XFF trust sets
    `--forwarded-allow-ips 127.0.0.1`.
- **Windows `acs`:** if the private DACL gets in the way, `icacls <ACS_HOME> /reset /T` restores
  inherited permissions. acs re-applies them on the next run unless the directory's DACL is
  protected. Set a protected ACL of your own to keep yours.
