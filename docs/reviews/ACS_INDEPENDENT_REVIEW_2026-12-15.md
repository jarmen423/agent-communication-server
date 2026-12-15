# Independent review: W3 branches of 2026-12-15

Reviewer: W3-REV (Claude Opus 5.5), independent of the W3A and W3C workers.
Date: 2026-12-15. Nothing was merged to `main`. The only branch pushed is the one
that holds this file.

| Branch | Tip | Worker | Commits over `main` | Diff |
|---|---|---|---|---|
| `test/security-proptest-suite-20261215` | `8eb93c8` | W3C-FUZZ | 36 | 101 files, +5222 / −422 |
| `feat/enterprise-hardening-20261215` | `3839ce3` | W3A (stopped at its usage cap) | 9 | 97 files, +7835 / −532 |
| `feat/homepage-iter2-verified` | `aac38fa` | W3A | 49 | 215 files, +23167 / −77 (191 of them under `site/`) |

All three branches contain `origin/main` (`b6f8073`), so none of them needs a rebase.

This branch is `main` plus this one file, and its commit is marked `[skip ci]`. A CI run of it would
fail the way a fresh run of `main` does today: cargo 1.100 moved test executables, which breaks 24
Rust tests (§2). All three branches carry the fix.

## 0. Verdicts

| Branch | Verdict | In one line |
|---|---|---|
| `test/security-proptest-suite-20261215` (W3C) | **APPROVE**, merge first | Every gate is green on a clean checkout, and mutation tests confirm the regression tests catch reverted fixes. One fix can be bypassed (#8, R1), two are partial (#11, A6) and one has a sibling (#16, R4). None of that is a regression against `main` (§3.4). |
| `feat/homepage-iter2-verified` (W3A) | **APPROVE**, merge second | Only `site/` and docs, plus two patches identical to ones already on W3C. Owner decisions in §5. |
| `feat/enterprise-hardening-20261215` (W3A) | **FIX_FIRST**, merge last | Green on its own, but it **breaks the build once W3C is in** (§1.2, a one-line fix). Its new `mcp_remote` stream cap can be pinned by clients that never read, turning one stalled client into a global 503 (M-1). `acs env` has a PowerShell injection (A-10). Its ship brief was never written. See §4.6. |

**The combined merge does not compile as Git produces it.** Git reports no conflicts, but
W3A removed an import that W3C's new code uses. With the one-line fix in §1.2, every local gate
I ran on the combined tree passes: clippy, both umasks, bound and durable modes (§1.3).

## 1. Combined merge dry run

This was done on a local throwaway branch, `integration/w3-dryrun-20261215`, which was never pushed:

- `bd61f12` merges W3C.
- `f28b8bd` merges W3A.
- `c60950b` merges the homepage branch.
- `65acb47` is the one-line fix-up from §1.2.

Each merge was built with `git merge-tree --write-tree` and `git commit-tree`. That is exactly what
`git merge --no-ff` produces when there are no conflicts.

### 1.1 Textual merge: no conflicts, and the order doesn't matter

| Check | Result |
|---|---|
| `git merge-tree` for W3C + W3A, W3C + homepage, W3A + homepage | no conflicts in any pair |
| The final tree for W3C→W3A→homepage, W3A→W3C→homepage, and homepage→W3C→W3A | identical: `799c9ee3e97e` |
| Commits carried on more than one branch | patch-identical: `7e4b9cd` = `cc4da87` = `badae05` (test layout); `4abce70` = `15f327d` (clippy); `9c4c38f` = `52a2b2f` (Hermes link) |
| Merged `Cargo.lock` | `cargo metadata --locked` resolves it unchanged |
| `main` + W3C + homepage compared with W3C's tip, outside `site/` and `docs/` | identical, so W3C's gate results (§3.1) cover that state |

### 1.2 Semantic conflict: the merged tree does not compile (BLOCKER for W3A)

W3A moved register/presence handling out of `src/router/state.rs` into `src/router/presence.rs`. It
then dropped `subjects` from the import list, because `state.rs` no longer used it. W3C added two new
uses of `subjects` in `state.rs`. The hunks don't overlap, so Git merges them silently.

```
$ cargo check --locked --workspace --all-targets --features tui     # on c60950b
error[E0433]: cannot find module or crate `subjects` in this scope
   --> src/router/state.rs:140:27
140 |             .strip_prefix(subjects::SEND_PREFIX)
error[E0433]: cannot find module or crate `subjects` in this scope
   --> src/router/state.rs:246:13
246 |         if !subjects::is_literal_subject(&dest) {
error: could not compile `nats-hub` (lib) due to 2 previous errors
error: could not compile `nats-hub` (lib test) due to 2 previous errors
```

Fix: one line, in whichever merge brings the second of the two branches in.

```diff
--- a/src/router/state.rs
+++ b/src/router/state.rs
@@ -12,7 +12,7 @@ use crate::audit::{self, Fields, Reason};
 use crate::client::AgentRegistry;
 use crate::manifest::stamp::{stamp, Sender};
 use crate::manifest::IdentityManifest;
-use crate::protocol::{valid_identity, Envelope};
+use crate::protocol::{subjects, valid_identity, Envelope};
 use crate::MetricsCollector;
```

With it, `cargo check --locked --workspace --all-targets --features tui` finishes with 0 errors and 0
warnings. There are no other compile-level interactions. I checked these points of contact explicitly:

- `on_register`/`on_presence` keep their signatures in `presence.rs`, which W3C's `routing_props.rs` calls.
- `presence.rs` validates with the capped `valid_identity`.
- `exec.rs::quote` is intact for W3C's quoting property.
- Both new metrics are rendered (`router_invalid_subject_dropped_total`, `agents_online`).
- `count_dropped(subject)` is called with its new argument everywhere.

### 1.3 Gates on the combined tree (`65acb47`, with the fix-up)

Box: 4 cores, 7 GB, rustc/cargo 1.100, nats-server from `.tools/bin`, Python 3.12. The Rust and
Python suites ran under `scripts/dev/with_stack.sh`, which starts a private nats-server and
hub-server on random ports. `git status` was clean before and after every run.

| Gate | umask 0022 | umask 0077 | bound (`NATS_HUB_REQUIRE_BOUND=1`) | durable (`NATS_HUB_DURABLE=1`) |
|---|---|---|---|---|
| `cargo fmt --all -- --check` | ✅ | | | |
| `cargo clippy --workspace --all-targets --features tui -- -D warnings` | ✅ | | | |
| `scripts/dev/sync_plugins.sh --check` | ✅ copies in sync | | | |
| `with_stack.sh cargo test --workspace --features tui` | ✅ **610 passed, 0 failed**, 3 ignored (72 binaries) | ✅ 610 / 0 / 3 | ✅ 610 / 0 / 3 | ✅ 610 / 0 / 3 |
| `with_stack.sh pytest -q tests/python` | ✅ **757 passed, 0 failed**, 40 skipped | ✅ 757 / 0 / 40 | ✅ 758 / 0 / 39 | ✅ 757 / 0 / 40 |
| `make check-no-storage` | | ✅ | | |
| `cargo check --locked` (lockfile unchanged) | ✅ | | | |
| `check_commands.py` on the site's 91 commands, against the merged binaries | ✅ 0 refused | | | |

Compared with W3C alone (582 Rust, 696 Python), the combined tree adds W3A's tests: 28 Rust and
61 Python. W3C's brief explains the skips: tests that need the operator stack (`nsc`), the manifest
stack, or another platform. I did not run `make test-manifest`. The bound run has one fewer skip
because one test runs only in bound mode.

**Windows, compile level.** W3A's `make check-windows` command on the combined tree:

```
cargo clippy --locked --target x86_64-pc-windows-gnu -p acs -p nats-hub-client --all-targets --features nats-hub-client/tui -- -D warnings
```

✅ clean: 0 errors, 0 warnings, 203 crates checked, including `windows-sys`, `ring` (built with
mingw-w64 13.2), `keyring` and W3C's new `acs`/client tests. This is compile-level only. The
`client-platforms` CI job is what *runs* those tests on Windows and macOS (§2, step 3).

**Not covered locally:**

- **Operator stack:** `make test-remote-mcp`, `make test-acs` and operator mode need `nsc`.
- **Other platforms:** test runs on macOS and Windows, the `client-platforms` job W3A added to CI.
  Windows was compile-checked; see the end of this section.
- **Also CI-only:** the Playwright visualizer smoke test, `reuse lint`, and the release dry run.

Each branch's own CI covered the operator-stack suites, Playwright and REUSE (§1.4), and W3A's CI
also ran the macOS/Windows job. The combination has never run on CI. In particular, **W3C's new `acs` and client tests have never run on macOS or
Windows**: W3C's CI has no such job, and W3A's job didn't have W3C's tests. Push the combined branch
(§2) so CI runs them before it reaches `main`.

### 1.4 GitHub CI on each branch tip (existing runs, all green)

| Branch tip | Run | Jobs |
|---|---|---|
| W3C `8eb93c8` | ci 49645027197 | test, no-storage: success |
| W3A `3839ce3` | ci 49616949045 | test, no-storage, client (macos-latest), client (windows-latest): success |
| homepage `aac38fa` | ci 49617635222 | test, no-storage: success |

The `test` job covers:

- the suites in default, bound and durable modes, and the manifest suite;
- operator mode, the remote MCP end-to-end test and the `acs` end-to-end test;
- Playwright, REUSE and fmt.

W3A's CI also adds a `clippy -D warnings` step and `make test-umask`: pytest, plus `cargo test -p acs`
under 077. **CI never builds, lints or type-checks `site/`** (§5).

## 2. Exact merge order for Josh

Any order gives the same tree (§1.1). This order lands the green, well-tested work first and leaves
the one that needs work for last:

```bash
git fetch origin && git checkout main && git pull --ff-only     # main = b6f8073

# 1. W3C: security fixes + property suites. CI green, local gates green.
git merge --no-ff origin/test/security-proptest-suite-20261215 \
  -m "Merge W3C: security fixes and property-based test suites"

# 2. Homepage: site/ and docs only, plus two patches identical to ones W3C already carries.
git merge --no-ff origin/feat/homepage-iter2-verified \
  -m "Merge homepage iteration 2 (rebased, audited)"

# 3. W3A, after the FIX_FIRST items in §4.6. Bring main into the branch so CI runs the
#    combination, including W3C's tests on macOS/Windows, before it reaches main:
git checkout -B feat/enterprise-hardening-20261215 origin/feat/enterprise-hardening-20261215
git merge --no-ff --no-commit main    # no conflicts, but it does not compile until:
sed -i 's/^use crate::protocol::{valid_identity, Envelope};$/use crate::protocol::{subjects, valid_identity, Envelope};/' src/router/state.rs
cargo check --locked --workspace --all-targets --features tui
git commit -am "Merge main (W3C, homepage); restore the subjects import W3C's router checks use"
# ... FIX_FIRST commits, push, wait for green CI (ci: test, no-storage, client macos/windows) ...
git checkout main && git merge --no-ff feat/enterprise-hardening-20261215
```

To land all three today without W3A's fixes, apply the same `sed` inside the third merge before
committing (`git merge --no-ff --no-commit …`). Then every first-parent commit on `main` builds.
The gate results in §1.3 are for exactly that final tree.

After step 2, `main` is W3C's tested code plus site and docs (§1.1, last row). `main`'s last CI run
(2026-11-04) is green, but a fresh run fails today with stable cargo 1.100. Run 49608165166, on
`main`'s test code plus `site/`, failed at "Rust tests". Step 1 brings the fix (`7e4b9cd`).

## 3. W3C, `test/security-proptest-suite-20261215` (`8eb93c8`): APPROVE

### 3.1 Clean checkout gate (umask 0077, detached at `8eb93c8`, `git status` empty)

| Gate | Result |
|---|---|
| `scripts/dev/with_stack.sh cargo test --workspace --features tui` | ✅ **582 passed, 0 failed, 3 ignored** (70 test binaries, 265 s) |
| `scripts/dev/with_stack.sh .venv/bin/python -m pytest -q tests/python` | ✅ **696 passed, 0 failed, 40 skipped** (148 s) |
| `cargo clippy --workspace --all-targets --features tui -- -D warnings` | ✅ |
| `cargo fmt --all -- --check` | ✅ |
| `git status` after all gates | clean |

These match the counts in W3C's ship brief exactly. GitHub CI on the tip is green (§1.4); it covers
umask 0022 and the operator, remote MCP and `acs` end-to-end suites. CI has no clippy step on this
branch; clippy passes locally (above).

**No regressions.** No test was removed, ignored or skipped:

- The only two Rust tests that left their file were moved, unchanged, to `crates/acs/src/agents/tests.rs`.
- No `#[ignore]`, `skip` or `xfail` was added.
- W3C's brief reports that `main` itself fails 24 Rust tests under cargo 1.100. All 24 are the
  `client_bin()` layout bug fixed by `7e4b9cd`, which the other two branches carry too.

**Mutation spot check.** I reverted five fixes in the working tree and ran each one's regression
test, to see whether the test really fails without the fix:

| Fix | Mutation (merged-tree line) | Regression test | Fix reverted | Fix restored |
|---|---|---|---|---|
| #1 `32bdf24` | drop `identity.len() <= MAX_IDENTITY_LEN` (`crates/client/src/protocol.rs:128`) | `router::tests::oversize_recipient_is_dropped_not_published` | ❌ FAILED (`src/router/tests.rs:342`) | ✅ ok |
| #2 `aee47e6` | keep the self-asserted `meta.channel` on legacy sends (`src/router/state.rs:191-193`) | `router::tests::legacy_send_routes_by_subject_not_meta_channel` | ❌ FAILED (`tests.rs:362`) | ✅ ok |
| #9 `2122212` | keep the sender's `meta.timestamp` (`state.rs:199`) | `router::tests::router_clock_dates_every_routed_envelope` | ❌ FAILED (`tests.rs:451`) | ✅ ok |
| #3 `19a56ee` | no clamp on the lookback window (`crates/client/src/analytics.rs:25`) | `api_hostile_inputs::out_of_range_lookback_windows_do_not_panic` | ❌ FAILED (chrono panic) | ✅ ok |
| #5 `934a959` | allow `:` in wave/task ids (`crates/client/src/wave/ids.rs:47`) | `waves::colliding_task_keys_never_return_another_waves_task` | ❌ FAILED (`tests/waves.rs:339`) | ✅ ok |

All five tests catch the reverted fix. The tree was restored with `git checkout`, and `git status` was
empty afterwards. The script is in Appendix B.

### 3.2 Per-fix verification

"Agent" means a sub-reviewer read or reproduced it and I re-checked the cited lines; "me" means I
reproduced it myself. Line numbers are at `8eb93c8` unless noted.

| # | Fix | Verdict | Evidence |
|---|---|---|---|
| 1 | identity cap 128 | **HOLDS** | `crates/client/src/protocol.rs:126-132`. Every identity that becomes a subject token passes it: router, attach, API caller. Mutation-tested (§3.1). |
| 2 | literal destinations, legacy routes by subject | **HOLDS** for the router | `src/router/state.rs:191-199,246-252` (merged-tree lines) on the legacy, bound and durable paths; refusal notices too (`policy.rs:116-122`). Query-API reply subjects are not covered: R3. |
| 3 | lookback overflow panic, listener survives panics | **HOLDS** | `crates/client/src/analytics.rs:24-26`; `src/query_api/listener.rs:26-33`. No other chrono or integer panic was found reachable from API params. |
| 4 | quadratic `validate_tasks` | **HOLDS, with leftovers** | The pairwise loop is gone. Prefix hashing is still quadratic in scope *length* (R5), and `wave.create_task` skips the new caps (R7). |
| 5 | `:` in wave/task ids | **HOLDS** | `crates/client/src/wave/ids.rs:47`; `src/storage/wave.rs:388` re-checks stored ids. |
| 6 | ambiguous `<w>--<t>` session ids | **HOLDS** | `ids.rs:54`. A brute force over `{a,-,:}`, lengths ≤ 5, found 0 collisions for either join. |
| 7 | `session.create` squatting wave-task ids | **HOLDS** | `src/query_api/handlers/session.rs:56` covers every caller. Sessions squatted before the upgrade are kept (`src/orchestrator/dispatch.rs:106-110`). |
| 8 | planted `dispatch_ids` cancel another user's task | **BYPASSED** | R1. |
| 9 | router dates envelopes | **HOLDS** for envelopes | `state.rs:199` (merged tree). Session rows still take caller-supplied dates (R6). |
| 10, 10b | lock path aliases | **HOLDS** (Rust) | `crates/client/src/locks.rs:51-73`, idempotent. The Python mirror differs on U+001C–U+001F (R9). Case and Unicode are not normalized, by design. |
| 11 | WS bridge pre-auth timeout, connection cap | **PARTIAL** | R2: the deadline can be skipped, and 256 sockets lock the bridge. |
| 12 | `envelope.get` DM existence | **HOLDS** | `src/query_api/authz.rs:333-344`. `wave.status` is still an existence oracle (R11). |
| 13 | malformed `hub.pub.` subjects | **HOLDS** | `state.rs:139-145` (merged tree). |
| 14 | retention age overflow | **HOLDS** | `src/storage/retention/mod.rs:149-153`. Operator edge cases in R12. |
| 15 | origin normalization idempotent | **HOLDS** | `src/ws_bridge/config.rs:42-76`. |
| 16 | non-object payload breaks task results | **HOLDS**, but the same harm remains through another path | `mcp_remote/stored.py:100-101`. An oversized `status` still breaks results permanently (R4). |
| 17 | JWKS fetch throttle | **HOLDS** | `mcp_remote/auth.py:53-55`: one attempt per 30 s under a lock, for any `kid`. |
| 18 | id patterns, `close_session` | **HOLDS** | `mcp_remote/handlers.py:156-180,208` use fullmatch; `tools.py:173-176`. |
| 19 | stub CIMD bomb, timeout | **HOLDS** | `stub_control_plane/provider.py:298-310`: one total deadline, non-identity encodings refused, 64 KiB cap. |
| 20 | revoked grant revived | **HOLDS** | `provider.py:231-239`, `app.py:127-129`. A related dev-only gap: R10. |
| 21 | `"alice\n"` identity | **HOLDS** | `stub_control_plane/identity_rules.py:14,40` (fullmatch). |
| A1 | case-only identity collision | **HOLDS** | `crates/acs/src/agents.rs:120-122`; `create_new` in `local.rs:285-311`. No other per-identity path or name exists. |
| A2 | JWT newline adds a seed block | **HOLDS** | `crates/acs/src/local.rs:258-280`; `agents.rs:209-211`. |
| A3 | systemd unit injection | **HOLDS** | `crates/acs/src/daemon.rs:175-193`. |
| A4 | proxy sees loopback tokens | **HOLDS** | `crates/acs/src/api.rs:47-54` is the only HTTP client in `acs`. |
| A5 | lifetime overflow | **HOLDS** | `api.rs:165-169,260,285`. |
| A6 | tenant list O(n²) | **PARTIAL** | `normalize` is now linear and capped (`tenants.rs:156-183`), but the daemon re-parses every tenant on each 1 s tick under the operation lock (R8). |

Property suites: they run inside `cargo test --workspace` (fixed seed, 256 cases) and passed in every
run above. I did not repeat W3C's `PROPTEST_CASES=10000` soak.

### 3.3 Findings in W3C's scope

Severity is for a hub with per-identity credentials. **New** means not in W3C's brief.

| ID | Sev | Where | Finding | Status |
|---|---|---|---|---|
| **R1** | **Medium** | `src/orchestrator/dispatch.rs:155-160`; `src/query_api/handlers/wave.rs:133-165`; `src/orchestrator/commands.rs:101-106`; `worker_backends/task_registry.py:117-120` | **Fix #8 can be bypassed.** See below. | Code path checked link by link by me; the worker half reproduced by a sub-reviewer with the tip's own `InboxDispatcher`/`TaskRegistry`. New. |
| **R2** | **Medium** where the WS bridge is reachable by untrusted clients, otherwise Low | `src/ws_bridge/mod.rs:273-289` (`:280`), `ws.rs:30` (`:34` merged; handshake, no deadline), `http.rs:182-183` (static write, no deadline), cap `mod.rs:209-212` | **The WS bridge's pre-auth deadline can be skipped, and the new 256-connection cap makes that a lockout.** See below. | **Reproduced by me** on the merged build (`65acb47`). New in this form; W3C documented the >4 KiB variant as not fixed. |
| R3 | Medium (pre-existing); High if JetStream `strict: false` | `src/query_api/listener.rs:45-47`, `src/delivery/attach.rs:60-62,90-91` | **Reply-subject reflection.** See below. | Code checked by me; the sub-reviewer reproduced it with a stand-in that does what `listener.rs:45-47` does. Pre-existing, not a regression. New. |
| R4 | Low (pre-existing) | `mcp_remote/stored.py:108-112`, `handlers.py:78-81,207-210` (merged-tree lines) | `TaskView` takes `status`/`event` from **any sender** and always echoes `last_status`. A 130 000-character status from any tenant member therefore makes every later `get_task_result`/`cancel_task` exceed `MAX_RESULT_CHARS` (120 000) and fail. That is the harm #16 meant to end. Fix: take status/events only from `meta.from == worker`, and truncate them. | Reproduced in-process by a sub-reviewer; lines checked by me. |
| R5 | Low | `crates/client/src/wave/validate.rs:108-117` | `check_scopes` hashes every `/`-prefix of every scope. Within all the caps (1020 scopes of 1024 `/`) that is about 5×10⁸ bytes hashed per `wave.create`, and again at spawn (`commands.rs:76`): about 1000× better than before, but not linear. | Reasoned; a Python mirror took 0.34 s against 0.03 s for 1 MiB of ordinary paths. |
| R6 | Low | `src/query_api/handlers/session.rs:43-68`, `src/storage/session.rs:211-214` | `session.create` keeps caller-chosen `created_at` and `status`, and `session.list` applies LIMIT before the visibility filter. 50 sessions dated 9999 hide everyone's sessions from hub-tui's `{status: active, limit: 50}` query. The same class as #9, for sessions. | Reasoned. |
| R7 | Low | `src/query_api/handlers/wave.rs:133-165`; `authz.rs:257-266,391` | `wave.create_task` applies none of #4's caps (1000 tasks, 1024 scopes, 1024 bytes). Per-wave data is therefore unbounded, and `wave_visible` loads all of it for every non-admin `wave.list`: memory amplification. | Reasoned. |
| R8 | Low | `crates/acs/src/daemon.rs:44-63`, `tenants.rs:110,117,175-179`, `api.rs:122` | A6 residual. Every second, under `operation.lock`, the daemon parses `device.json` twice for each tenant. Tenant objects are stored verbatim, and response bodies are read without a cap. At the 1000-tenant cap, `acs agent add`/`tenant`/`logout` start failing with "another acs operation is running". | Reasoned. |
| R9 | Info | `mcp_server/hub_locks.py:45,115` (and the plugin copies) | Python `str.strip()` strips U+001C–U+001F; Rust `trim()` does not. `wait_for_files` can disagree with the server's conflict check. | Reproduced by a sub-reviewer (a differential test against a port of the Rust function). |
| R10 | Info (dev stub) | `stub_control_plane/store.py:104-106` | `connector_identity` reuses a record that a device re-registered after revocation. Re-consent then mints a connector token for the device-owned name. | Reproduced by a sub-reviewer. |
| R11 | Info | `src/query_api/handlers/wave_orch.rs:85`, `authz.rs:300,356` | `wave.status` answers "wave '<id>' not found" for a missing wave and "wave not found" for a hidden one: an existence oracle, the same class as #12. | Reasoned. |
| R12 | Info (operator) | `src/storage/retention/mod.rs:384` | `--retention-interval-secs 0` panics the pruner task (tokio interval), so retention stops silently. `--retention-days 0` deletes every unprotected envelope. Envelopes future-dated before #9 never age out. | Reasoned. |
| R13 | Low (UX) | `mcp_server/hub_handlers.py:52-57`, `hub-publish`, `hub-interact` | A user-supplied channel with non-ASCII or wildcard characters is now dropped by the router while the client reports "sent". No in-repo producer of generated ids or channels breaks (uuid-based ids, `task_channel_for`). | Reasoned. |

**R1: how #8 is bypassed**

1. Any agent can subscribe to `channel.wave.>` (`src/bin/hub_admin/acl.rs:113`), so it can read the
   victim task's dispatch id `D`. That is the `reply_to` on the worker's events, and as a UUID it is
   a valid task id.
2. The attacker creates its own wave `MW` and calls `wave.create_task {task_id: D, worker: <victim's
   worker>, status: "running"}`. `wave_create_task` stores the caller's status as given.
3. The goal is sized so the 1 MiB API request fits but the `session_start` doesn't.
4. `wave.spawn MW` re-dispatches the "running" task. `send_dispatch` records a dispatch id only after
   a successful send (`dispatch.rs:75-85`), and the failure is only logged.
5. A cancel (`wave.cancel`, the timeout, or the liveness sweep) reaches
   `release_task(cancel=true)`. That falls back to `task.task_id` = `D` and DMs `{"action":"cancel",
   "task_id": D}` as `hub-orchestrator`.
6. Orchestrator cancels pass the accept policy (`policy.rs:46-51`). The worker's
   `may_cancel(D, by="hub-orchestrator")` is true because the victim's turn was also started by
   `hub-orchestrator`, and `wave_id`/`session_id` are not compared. The victim's running turn is
   cancelled.

Fix:

- Drop the `unwrap_or_else(|| task.task_id.clone())` fallback: no recorded id, no cancel.
- `wave.create_task` should force `pending` and clear any result or timestamps.
- Workers should require that the cancel's `wave_id`/`session_id` match the turn. W3C's §2.2 lists
  that as optional defence in depth; it is needed.

**R2: how the WS bridge is locked**

- `peek_request_head` treats any `\r\n\r\n` in the buffer as the end of the head, so a request that
  *starts* with a blank line ends the 10 s deadline at once.
- `\r\n\r\nGET /ws HTTP/1.1\r\nUpgrade: websocket\r\n` (45 bytes) is then routed to tungstenite's
  handshake. httparse skips the leading blank lines and waits for the rest of the head with no
  deadline.
- Before W3C the bridge had no cap, so this cost one FD per socket. Now 256 such sockets hold every
  slot, and every other client (visualizer, `hub-tui`) is reset at once.

Measured on `65acb47`:

- A plain partial head was closed at 10.0 s.
- The CRLF-prefixed head was still open at 25 s.
- With 256 of them held, a legitimate `GET /index.html` was reset in 0.2 ms.
- 256 slow readers of `vendor/p5.min.js` (complete head, never read) did the same.
- Both cases recovered only when the attacker closed its sockets.

The cap still protects the rest of hub-server from FD exhaustion, which is why W3C is a net
improvement here.

Fix: put one deadline over everything from accept to the end of the upgrade or response, including
`accept_hdr_async` and the static `write_all`; consider a per-peer limit. W3C deferred this to W3A's
`ws.rs` rework, which didn't do it (§4.5).

**R3: how replies are reflected**

- Both listeners publish their response to whatever reply subject the requester set. They publish
  on hub-server's connection, which may publish `channel.>`, `hub.>` and `$JS.API.>`
  (`src/bin/hub_admin/acl.rs:153-160`; `config/nats-server.prod.conf.example:100`, with
  `allow_responses: true`).
- An agent allowed only `hub.api.<self>.>` can make hub-server publish its JSON to
  `$JS.API.STREAM.PURGE.<stream>`. That emptied a 5-message stream when JetStream ran with
  `strict: false`; default strict mode rejected the unknown `ok` field. It can also target other
  identities' `hub.pub.<id>.*` subjects, where the body fails envelope decoding.

Fix: answer only on `_INBOX.` subjects (ideally `_INBOX.<caller>.`), and narrow hub-server's
`$JS.API.>`.

### 3.4 Why APPROVE despite R1 and R2

Neither is a regression. On `main`, #8 is open in its simpler form, and the WS bridge has no deadline
or cap at all. W3C closes four Highs that any authenticated agent can trigger on `main`:

- one DM drops hub-server's NATS connection;
- legacy sends choose their destination and can poison the durable consumer;
- one API call ends the query API;
- one `wave.create` costs 445 s of CPU.

Holding the branch keeps those open. Merge it first, and track R1 and R2 as P1 follow-ups (§6).
Correct the ship brief: #8 is partial, #11 is partial, and #16 has a sibling (R4).

## 4. W3A, `feat/enterprise-hardening-20261215` (`3839ce3`): FIX_FIRST

### 4.1 What W3A was asked for, and what is on the branch

W3A stopped at its model's usage cap at about 20:13 UTC. Its last push was `3839ce3` at 18:36 UTC.
In its thread, its two internal reviews ("Review hub-server audit code", "Review mcp_remote abuse
defense") finished at about 19:05 UTC and a verification run at about 19:12 UTC. **Nothing after
18:36 was pushed**, so whatever those reviews found is either unfixed or sits uncommitted on W3A's
devbox. Check that box (`git status`, `git stash list`) before closing its thread.

| W3A's assignment | State on the branch | Evidence |
|---|---|---|
| 1. Rust and Python tests pass under umask 0022 **and** 0077 | **Done**, but CI only partly guards it | `cc4da87` fixes `test_config_install_preserves_home_and_config_mode` (it assumed 0022) and the cargo 1.100 layout. CI's new `make test-umask` (`Makefile:41-43`) runs only pytest and `cargo test -p acs` under 077. **I ran the full Rust and Python suites of the combined tree under 077: 610/0 and 757/0** (§1.3). |
| 2. `mcp_remote` per-identity and per-IP limits, body/stream caps, 429 + Retry-After, audit, flood tests | **Done, with defects** | §4.2. |
| 3. Audit events and counters for auth failures, rate limits, ACL denies, drops and join/leave | **Done, with defects** | 27 reasons, all with counters from zero; a bounded writer thread; a 0600 file that follows rotation; a flood limit; every reason provoked by a test (`3839ce3`). Coverage gaps and false positives in §4.3. |
| 4. Windows-safe `acs` and workspace, CI matrix, npm and Homebrew dry runs | **Mostly done** | The `cfg` gates read correctly. CI adds `client-platforms` (macOS, Windows); the release adds a Windows zip; npm and Homebrew have dry runs with smoke tests. `Formula/acs.rb` matches the real v0.0.3 `SHA256SUMS` (I downloaded and verified it; the x86_64 archive contains `acs`). Defects in §4.4. |
| 5. Homepage rebase and audit | **Done** (separate branch, §5) | |
| `SHIP_BRIEF_W3A.md` | **Missing** | Not on either W3A branch. |

### 4.2 `mcp_remote` abuse defense

What works:

- **Per-caller token buckets.** The caller is the verified token's tenant and identity, or the client
  IP with IPv6 grouped by /64. Buckets are checked and updated with no `await` in between, and each
  table is capped at 100k entries (about 27 MB).
- **Body cap.** A declared length over the cap gets 413; a chunked body is cut at the cap; a stalled
  body gets 408; no body is read before auth.
- **Audit and metrics.** Audit lines are JSON with `\n` escaped and never contain a token. Metric
  labels come from closed sets.
- **Tests.** The branch's 46 remote-MCP tests pass at the W3A tip, and **79/79** in the merged tree
  (with W3C's `test_remote_mcp_hardening.py`).
- **Merge.** Both branches' `mcp_remote` changes survive and work together, and the merge improves
  one thing: W3C's JWKS throttle closes M-4.

| ID | Sev | Where (at `3839ce3`; `guard.py`/`pool.py` are identical in the merge) | Finding | Status |
|---|---|---|---|---|
| **M-1** | **High** where uvicorn is reachable directly or through a non-buffering (L4) front end; lower behind a buffering proxy | `mcp_remote/guard.py:161-165,174-193` | **Clients that never read pin stream slots, even without a token, until every caller gets 503.** See below. | Code path checked by me; reproduced by a sub-reviewer (`total_streams=16`, `max_stream_secs=3`, per-IP rate raised only to speed it up): 16 anonymous connections from 2 IPs held 16/16 slots 23 s after the deadline fired, and a valid `whoami` got **503**. |
| **M-2** | **High** if any `NATS_*` auth variable is set for the process (e.g. run under `acs exec`); pre-existing | `mcp_remote/pool.py:153-156`; `nats_connect.py:256-263,291-300` | **Every remote-MCP user can end up as one NATS identity.** See below. | Code checked by me; reproduced by a sub-reviewer against a fake NATS server that records CONNECT (env unset: `_INBOX.web-1` signed by web-1's key; env set: `_INBOX.acs-exec-id`). |
| M-3 | Medium | `mcp_remote/__main__.py:52,71-73,131-133`; `docs/REMOTE_MCP.md:234-237` | **The per-IP limit can be bypassed with a forged `X-Forwarded-For`.** See below. | Reproduced by a sub-reviewer against a real `python -m mcp_remote`: 300 requests, each with a new XFF, gave 0×429 against 70×429 without XFF. 80 forged `client_ip` values were audited. |
| M-4 | Medium, **W3A alone only; the merge fixes it** | `mcp_remote/app.py:172-175`; `auth.py:104` | Auth runs outside the guard, and W3A's `auth.py` has no refetch throttle while no key is loaded, so unauthenticated junk-`kid` requests each fetch JWKS (200 → 200 fetches). **In the merged tree, W3C's `99c5326` throttle makes it 200 → 1.** Keep the merged `auth.py`. | Reproduced by a sub-reviewer on both trees |
| M-5 | Medium-Low | guard, anonymous path | An **expired** token makes the caller anonymous, so it shares the IP bucket with every user behind the chat platform's egress IP. It gets 429 with no `WWW-Authenticate` instead of the 401 that would make it refresh: 40 expired tokens gave 30×401 and 10×429. This contradicts `REMOTE_MCP.md:201` ("An identity is never limited by its IP"). | Reproduced by a sub-reviewer |
| M-6 | Medium (pre-existing) | `mcp_remote/pool.py:89-91,163-171` | **The pool orphans connections.** `_evict_over_cap` can evict an entry whose connect is still in flight, and the new connection is then never drained (`max_reconnect_attempts=-1` keeps it alive): with `max_conns=2`, 9 connections were made and 5 were still open after `close()`. Entries are also created before credentials are fetched and are never removed on failure: 20 000 refused identities left 20 000 entries. | Reproduced by a sub-reviewer |
| M-7 | Low | `mcp_remote/audit.py:143-160`; `__main__.py:135` | Lines lost inside the writer thread aren't counted: with `/dev/full` as the sink, 5 events gave 0 lines and `audit_dropped` = 0, so `AUDIT_LOG.md:200`'s alert can't fire. `close_sink()` raises at shutdown. A surrogate in a token's `kid` silently drops that `auth_failure` line. | Reproduced by a sub-reviewer |
| M-8 | Low | `mcp_remote/metrics.py:121-130` | The `/metrics` timeout is per line, not per request, with 64 header lines allowed. 16 clients each sending one header line every 4 s locked out Prometheus (503), and one slot can be held for 325 s. | Reproduced by a sub-reviewer |
| M-9 | Info | `audit.py:133` | `ensure_ascii=False` leaves U+2028/U+0085 from attacker-chosen `kid`/`path` unescaped, so a reader that splits on Unicode line breaks (`str.splitlines()`) sees one audit line as two. Use `ensure_ascii=True`. | Reproduced by a sub-reviewer |

**M-1: how clients pin the stream slots**

- `tracking_send` has no write timeout (`guard.py:174-180`).
- After `move_on_after(max_stream_secs)` fires, the closing `await send(...)` (`guard.py:191,193`) runs
  outside any deadline, so the `finally: streams.leave` at `:164-165` never runs while the peer
  isn't reading.
- Anonymous requests take a slot too (`:149-150`). A client that pipelines `GET /mcp` on a few
  connections and never reads therefore keeps every one of their slots for as long as the TCP
  connection stays open.
- Per-IP stream caps bound one address, but with M-3 a single host can use many keys.
- A buffering front end (nginx's default, Cloudflare) should absorb the anonymous variant (reasoned).
  SSE responses send `X-Accel-Buffering: no`, so an authenticated client can still pin its own
  identity's slots through nginx.
- This is new with W3A: without shared slots, a non-reading client only held its own connection.
- Fix:
  - wrap every send in `anyio.fail_after(write_timeout)`;
  - bound the post-deadline send, or skip it and close;
  - send `Connection: close` on anonymous refusals;
  - add a test that uses a real socket with a zero receive window. The in-process httpx transport
    used by `test_a_stream_that_outlives_the_limit…` has no flow control.

**M-2: how every user becomes one identity**

- `PerIdentityNats._connect` still goes through `connect_nats`. That reads
  `NATS_CREDENTIALS_FILE`/`NATS_NKEYS_SEED`/`NATS_TOKEN`/`NATS_USER` from the environment when they
  aren't passed.
- nats-py then uses the credentials file instead of the pool's per-identity JWT and signature
  callbacks.
- W3C flagged this (its brief §2.2) after W3A had already stopped.
- Fix: connect without env auth (`nats.connect` with only the callbacks, or a `use_env_auth=False`
  switch). Passing `None` falls back to the env.

**M-3: how the per-IP limit is bypassed**

- uvicorn honours XFF from `forwarded_allow_ips`, which defaults to `127.0.0.1`. With `--host
  127.0.0.1` (the default), any same-host front end that passes the client's XFF through is
  trusted: stunnel, HAProxy `mode tcp`, nginx `stream`, `ssh -R`.
- A forged XFF then gives a fresh bucket per request.
- `Forwarded`/`X-Real-IP` are ignored, which is correct.
- Fix:
  - trust no proxy unless one is configured;
  - refuse `*`;
  - document that the proxy must overwrite or append XFF (`REMOTE_MCP.md:234-237` only warns about
    shared buckets).

**The tests assert less than their names claim:**

- **"Legitimate identities lose nothing"** (`test_remote_mcp_abuse.py:19-71`,
  `test_remote_mcp_flood.py:121-167`): each legitimate identity sends 15 requests against a burst of
  20, and 490 in all is far below the 1024 process cap. It only proves the buckets aren't shared;
  the global cap, where M-1 bites, is never stressed.
- **The pool audit test** stubs out `connect_nats`, which hides M-2, and never races eviction (M-6).

Smaller items:

- A refused 413 still spends a rate token, against `REMOTE_MCP.md:222`.
- The 504 at the deadline is undocumented.
- `0600` applies only to a newly created audit file.
- `requirements.txt` allows `mcp>=1.19`, while the deadline's cleanup is only verified on 1.30.

### 4.3 hub-server audit log and metrics

| ID | Sev | Where (at `3839ce3`) | Finding | Status |
|---|---|---|---|---|
| **A-1** | Medium-Low | `src/orchestrator/inbound.rs:97-112`; `src/router/policy.rs:226-250` | **A false `acl_denied/foreign_sender` alert names `hub-server` itself.** When the accept policy refuses the orchestrator's `session_start`, the router publishes a terminal notice *from `hub-server`* on `wave.<w>.task.<t>`. The orchestrator's `channel.wave.>` handler sees a sender that isn't the worker and audits it as spoofing. `on_rejection` already handles that notice. Skip `from == "hub-server" && rejected && refused_sender == hub-orchestrator` before the check. | Code path checked by me |
| A-2 | Low | `src/query_api/authz.rs:272-299,370,384`; `handlers/wave.rs:193-196,212-215,297-300`; `handlers/session.rs:74-77` | `api_not_visible` is audited for records that **don't exist**: a typo'd or deleted id shows up as a denial. Audit only when the record exists. | Reasoned |
| A-3 | Low | `src/audit.rs:41-43,158-171` | The line budget is shared per *event* across all reasons and identities. About 21 refused DMs per second suppress every other `acl_denied` line (lock, manifest, foreign_sender): the counters stay right, but who did what is lost. Use a per-(event, identity) or per-reason budget. | Reasoned |
| A-4 | Low | `src/bin/hub_server/metrics.rs:11-13,45-48,67-71` | `/metrics` allows 16 scrapes at once, each held up to 5 s, so about 3.2 silent connections per second keep Prometheus out. A slot can only leak on a handler panic; add a drop guard. | Reasoned |
| A-5 | Low | `src/bin/hub_server/shutdown.rs:74-77` | The audit queue is flushed only on signal shutdown. A `run_server` error or a NATS-closed exit drops the lines most likely to explain it. | Reasoned |
| A-6 | Low | `src/router/presence.rs:212-235`, run from `src/router.rs:271,310` | The presence sweep clones every registry record on the router task every ≤10 s. On a permissive hub, 100k forged registrations mean a 100k-record clone, and 100k audit lines plus `info!` lines at the TTL. The sweep also uses wall-clock time, so a clock step larger than the TTL makes every agent "leave" and rejoin. The online set is capped at 100 000 (`presence.rs:32,57`); nothing was lost in the move from `state.rs`. | Reasoned |
| A-7 | Low | listed | **Refusals and drops that never reach `audit::emit`**, against the commit's "every refusal and drop": `src/ws_bridge/http.rs:129-142` (static path traversal, 403); `src/delivery/attach.rs:63-68` (invalid attach identity); `src/locks/mod.rs:265-268`; `src/query_api.rs:132` (invalid JSON, which under bound mode also skips `legacy_api_subject`); `src/router.rs:330-332` (failed publish); `src/orchestrator/inbound.rs:21-27,114-124`. After the merge, also W3C's two new router drops: `src/router/state.rs:143-145` (malformed send subject) and `:246-252` (non-literal destination), which only count a metric. There are double counts too: a refusal after the reply-lookup budget runs out emits both `rate_limited` and `acl_denied` (`policy.rs:71-84,116-125`), and durable redeliveries re-audit (`durable.rs:103-106`). | Lines checked by me for the W3C pair; the rest reasoned |
| A-8 | Info | `src/ws_bridge/ws.rs:30-36,56-64`; `src/audit/sink.rs:175-180`; `src/audit.rs:146-153` | `ws_lagged` lines carry no `client_ip`. Rotation is noticed at most once a second, so logrotate should use `delaycompress`. A line dropped on a full queue loses its `suppressed` count. | Reasoned |
| A-9 | Info | `docs/AUDIT_LOG.md:35-37` | The doc says "a slow sink never slows routing". That holds for audit lines, but every refusal still writes a synchronous tracing `warn!` (`state.rs:86,117,147,175,257`). | Reasoned |

These all checked out with nothing found:

- values are JSON-escaped and each field is cut at 256 characters, so a line stays under about 14 KB;
- no token, payload, credential or request URI is ever logged;
- the queue never blocks;
- the file is 0600 on creation;
- metric labels come from a fixed set;
- the register/presence move to `presence.rs` lost no validation, bound-identity check, registry
  write or mirror write.

### 4.4 Windows, `acs`, packaging

| ID | Sev | Where (at `3839ce3`) | Finding | Status |
|---|---|---|---|---|
| **A-10** | **Medium** | `crates/acs/src/exec.rs:84-86,106` | **The PowerShell output of `acs env` can be broken out of.** `quote_powershell` doubles only the ASCII `'`. PowerShell's tokenizer also treats U+2018–U+201B as single-quote characters inside a verbatim string. A `NATS_URL` from the server (`api.rs:294`, not validated) such as `wss://h’; Start-Process calc; ’` runs code under the documented `acs env <id> \| Out-String \| Invoke-Expression` (`docs/PACKAGING.md:30`). A Windows profile path such as `C:\Users\O’Brien` breaks it without any attacker. Fix: double every single-quote character PowerShell recognizes (`'` and U+2018–U+201B), or emit base64 and decode it, and validate `nats_url` at login. W3C's POSIX quoting property doesn't cover this function. | Code checked by me (`exec.rs:84-86`, `api.rs:294`); a sub-reviewer's PowerShell-tokenizer model: every failure over 20 000 random values contained U+2018–U+201B, and there were 0 once all five were doubled. Not run in real pwsh (none on the box). |
| **A-11** | **Medium** (Windows, custom `ACS_HOME`) | `crates/acs/src/local.rs:91-95,108-112,131-135`; `daemon.rs:51-53` | **Private `acs` files have no access control on Windows.** The 0700/0600 modes exist only under `cfg(unix)`. Under the default `%USERPROFILE%\.config\acs`, the profile's ACL protects the nkey seeds and the refresh-token file. Under the documented `%ACS_HOME%` (`docs/PACKAGING.md:28`), e.g. `D:\acs`, they inherit the drive's ACL, which usually lets other local users read them. Those users can also stop the daemon by creating `daemon.stop`. Fix: give the root an owner-only, non-inherited ACL, or refuse a root that grants others access. | Code checked by me; Windows ACL inheritance reasoned |
| A-12 | Low | `crates/acs/src/exec.rs:166-170` | Windows: `acs exec`/`acs worker run` have no Ctrl-C handler. The first Ctrl-C kills `acs`, loses the exit code, and leaves the child running. | Reasoned |
| A-13 | Low | `packaging/npm/acs/lib/launch.js:12,42` | The npm launcher swallows a SIGINT that doesn't come from a terminal (`kill -INT`, `timeout -s INT`, IDE runners): launcher and child both kept running. | Reproduced by a sub-reviewer |
| A-14 | Info | `crates/client/src/bin/hub_worker/tree.rs:95-107` | No `KILL_ON_JOB_CLOSE`, so the command's tree survives if hub-worker itself dies, the same as on Unix. The spawn-to-assign race is documented in the code, and handles are closed on every path. | Reasoned |
| A-15 | Info | `packaging/npm/build.py:12-14`, `smoke.sh:16`; AGENTS.md | `build.py` and `smoke.sh` cite `packaging/release/npm_smoke.sh` and `tests/python/test_packaging_npm.py`, which don't exist. AGENTS.md says `acs` "builds and runs" on Windows, but `acs up` refuses there. Files now over the repo's ~400-LOC guideline: `tests/audit_events.rs` (555), `src/query_api/authz.rs` (470). `Formula/acs.rb` at the repo root is installable by anyone who taps the repo by URL; it pins v0.0.3, which predates today's fixes. | Checked |

These checked out:

- release.yml has no `${{ }}` in `run:` lines, and permissions are `contents: read` except the
  tag-only `publish` job;
- nothing publishes to npm or a tap;
- `build.py` reads only named archive members (no tar or zip slip) and refuses archives missing from
  or not matching `SHA256SUMS`;
- the launcher passes argv, exit codes and death-by-signal through;
- `tests/python/test_packaging_dist.py` and `test_packaging_launcher.py`: 15 passed under umask
  0022, 15 under 0077.

### 4.5 Work W3C handed to W3A

W3C's brief (§2.1–2.2) deferred some items to W3A's rewrites. W3C wrote it at 20:23 UTC, after W3A
had stopped at 20:13, so **W3A never saw this list**. None of these is fixed on W3A's branch or in
the merged tree:

- **WS handshake deadline** for heads over 4 KiB. It is the root of R2, and `ws.rs` gained no
  deadline.
- **`mcp_remote/pool.py` env credentials:** M-2.
- **`acs exec`/`acs env` env stripping:** `NATS_TLS_*`/`NATS_CA_FILE` still pass through
  (`crates/acs/src/exec.rs:13-19`). `ACS_SERVICE_KEY` is removed for `exec` and already was on
  `main`.
- **Docs:** `docs/REMOTE_MCP.md:347-348` still says CIMD fetching doesn't block private ranges, while
  the stub's guard exists (`REMOTE_MCP.md:292`).

### 4.6 FIX_FIRST: what has to happen before W3A merges

1. **The one-line `subjects` import** (§1.2) in the merge that brings W3C and W3A together.
   Without it, nothing builds.
2. **M-1:** stream slots pinned by clients that never read. The new guard turns one stalled
   client into a global 503, so it has to be fixed before the "abuse defense" ships.
3. **A-10:** PowerShell quoting. It is new code and a documented usage; fix it before Windows
   `acs env` ships.
4. **`SHIP_BRIEF_W3A.md`**: what changed, test counts, flood-test proof, packaging dry runs,
   rollback. Also recover or discard whatever W3A left uncommitted on its devbox after 18:36 UTC.
5. **Run CI on the combined branch** (§2, step 3), so W3C's new `acs`/client tests *run* on macOS
   and Windows. Locally they only compile for Windows (§1.3).

Do these in the same pass; they're small, and two are pre-existing:

- **M-2**, env credentials in the pool (pre-existing, one call site);
- **M-3**, the XFF trust default and its docs;
- **A-11**, Windows ACLs;
- **A-1**, the false spoofing alert.

Everything else in §4.2–§4.4 can be follow-up (§6).

## 5. Homepage, `feat/homepage-iter2-verified` (`aac38fa`): APPROVE

**What the branch is:**

- `origin/iter2/homepage` rebased onto `main`: 42 commits, 7 merges kept, `site/` tree unchanged by
  the rebase.
- Four fixes: the Hermes link, the hosted quick start, eslint, and `SITE_URL`.
- An audit folder: `docs/homepage-audit-2026-12-15/`, with screenshots, `report.json`, `audit.mjs`
  and `check_commands.py`.
- One test-support commit, `badae05`, patch-identical to `cc4da87`/`7e4b9cd`.

Outside `site/` and `docs/` it changes only `tests/` (the shared test-support fix). It merges cleanly
with both other branches in any order.

**What I checked:**

| Check | Result |
|---|---|
| CI at `aac38fa` | green (run 49617635222). **But CI never builds, lints or type-checks `site/`** (`.github/workflows/ci.yml` has no site job), so the green run says nothing about the site. W3A's audit ran the build locally. |
| The site's commands against the **merged** binaries | I re-ran `check_commands.py` against `target/debug` built from `65acb47`: **91 commands, 53 of them `acs`, 0 refused**. The merge doesn't invalidate any command the site shows. |
| Docs the site renders (`site/content/docs-manifest.ts`) after the merge | W3C changes `SECURITY.md`, `WAVES.md` and `FILE_LOCKS.md`; W3A changes `REMOTE_MCP.md` and `ACS_CONNECTOR.md`. Compared with the audited state: no heading removed or renamed (one added, `## Abuse limits`) and one new link (`AUDIT_LOG.md`), which resolves to the GitHub blob once merged. No fragment link breaks. |
| `site/www-redirect/index.js` | Forces the apex hostname and https, keeping path and query: no open redirect. |
| `site/public/_headers` | `nosniff`, `Referrer-Policy`, `X-Frame-Options: DENY`, `Permissions-Policy`. There is no CSP: harmless for a static site, but worth adding. |
| Third-party requests, secrets | No analytics or trackers, no keys or account ids. `fonts.googleapis.com` is used only at build time for OG images (`site/lib/og.tsx:26`); next/font self-hosts the page fonts. |
| Experiments | 111 files under `site/experiments`. `build:static` deletes `out/experiments` before deploy (`site/package.json:20`), so they're in the repo but never shipped. |

**Owner decisions and small follow-ups (not blockers):**

1. **Next.js 16.4.4 advisories** (`site/package.json:25`). W3A's `npm audit` found 11: 1 critical,
   2 high. The Next.js ones are server-runtime features a static export doesn't ship. The critical
   one is `cross-spawn` on Windows, in the lint toolchain. Upgrade to ≥ 16.5.1 when convenient.
2. **`SITE_URL` origin** (`2acc8d6`, `site/content/site.ts:15`). This makes
   `agentcommunicationserver.app` the canonical origin for OG images, sitemap and canonical links.
   The live site currently names `acs.agentmemorylabs.com`. It's the owner's call; revert, or set
   `NEXT_PUBLIC_SITE_URL`, if the hosted app is meant to be canonical.
3. **A temporary font trial ships in production.** `site/app/layout.tsx:83` mounts `<FontTrial/>` on
   every page (hidden unless `?fonts`), and `site/app/globals.css:9` imports `display-trial.css`
   globally. Both are marked "TEMPORARY … Delete after the pick" (`site/components/font-trial.tsx:16`).
4. **Missing scripts.** `check:shaders` and `check:links` (`site/package.json:18-19`) point at
   scripts that don't exist.
5. **Add a CI job** for `site/`: `npm ci && npm run lint && npm run typecheck && npm run build:static`.
6. **The hosted service was down** during W3A's audit (HTTP 530, Cloudflare 1033 on every path of
   `acs.agentmemorylabs.com`). The site's Sign-in, Terms and Privacy links and `acs login`'s default
   server all go there. **It was still down during this review:** `GET
   https://acs.agentmemorylabs.com/healthz` returned 530 with body `error code: 1033` (2026-12-15,
   22:11 UTC), while `https://agentcommunicationserver.app/` returned 200. It's operational,
   not this branch.
7. **Repository weight.** The branch adds about 19 MB, mostly binary, to permanent history:
   - 7.8 MB of audit screenshots and JSON in `docs/homepage-audit-2026-12-15/`;
   - 11.5 MB under `site/`, including about 4 MB of `.webm` recordings in `site/experiments/*/capture*/`.

   If that matters, drop the recordings and keep the screenshots out of `main`, e.g. as a CI
   artifact or a release asset.

I did not rebuild the site or re-run Playwright: it needs `npm ci` and a browser download, and W3A
reports that `next build` refuses agent sessions. So the "0 console errors, 0 broken links/images"
result is W3A's, recorded in `docs/homepage-audit-2026-12-15/report.json`.

## 6. Follow-ups, in priority order

**P0, before or inside the W3A merge**

1. The `subjects` import (§1.2).
2. M-1: stream slots pinned by clients that never read.
3. A-10: PowerShell quoting.
4. `SHIP_BRIEF_W3A.md`.
5. CI on the combined branch (§2, step 3).

Same pass, small:

- M-2: env credentials in the pool.
- M-3: XFF trust default.

**P1, next security pass**

- R1: the #8 cancel bypass. Remove the dispatch-id fallback, force `pending` in
  `wave.create_task`, and have workers match `wave_id`/`session_id`.
- R2: one deadline from accept to the end of the upgrade or response in the WS bridge, plus a
  per-peer limit.
- R3: query-API and attach replies only on `_INBOX.<caller>.`, and narrow hub-server's `$JS.API.>`.
  Check that production JetStream runs with strict mode.
- A-11: Windows ACLs for `ACS_HOME`.
- A-1: the false `foreign_sender` alert.
- R4: `TaskView` takes status and events only from the worker, and bounds them.
- M-5: expired tokens get 429 instead of 401.
- M-6: the pool orphans connections.

**P2**

- R5–R8, R13.
- A-2 to A-7, A-12, A-13, M-7 to M-9.
- W3C's own §2.2 list: per-caller limits on `hub.api`, unbounded retention protection, the stub's
  SSRF gaps.
- §4.5 leftovers.
- Homepage items 1–5 and 7 (§5).

**Docs to correct**

- W3C's ship brief: #8 and #11 are partial, and #16 has a sibling (R4).
- `refocus-iteration-2.md` §4.1 should say identities are `{1,128}`; W3C left that file to its owner.
- `docs/REMOTE_MCP.md:347-348` (CIMD guard).
- `docs/AUDIT_LOG.md:35-37`.
- The two missing paths cited in `packaging/npm` (A-15).

## Appendix A. How this review was done

- **Refs** were fetched from `origin` at 21:37 UTC: `main` `b6f8073`, W3C `8eb93c8`, W3A
  `3839ce3`, homepage `aac38fa`.
- **Box:** a boxes.dev devbox with 4 cores, 7 GB RAM and no swap. rustc/cargo 1.100.0, clippy
  0.1.100, rustfmt 1.11.0, Python 3.12.3, node 22.23.4. Default umask 0077.
- **Gates** ran through a small wrapper: `umask <m>`, `source scripts/dev/lib.sh`, then the
  Makefile's exact commands, `scripts/dev/with_stack.sh cargo test --workspace --features tui` and
  `scripts/dev/with_stack.sh .venv/bin/python -m pytest -q tests/python`.
  - Clippy: `cargo clippy --workspace --all-targets --features tui -- -D warnings`, a superset of
    `cargo clippy -- -D warnings`.
  - Every gate recorded `git status --porcelain` before and after; both were empty every time.
  - The bound and durable runs set `NATS_HUB_REQUIRE_BOUND=1` and `NATS_HUB_DURABLE=1`, the same as
    `make test-bound` and `make test-durable`.
- **Four sub-reviewers ran read-only** (git object reads and scratch exports; no cargo, no changes
  to the checkout). They ran Python experiments, live `mcp_remote` processes and private
  nats-servers on random ports:
  1. W3C's Rust core fixes;
  2. W3C's WS bridge, locks, remote MCP, stub and `acs` fixes;
  3. W3A's `mcp_remote` limits;
  4. W3A's Rust audit log, Windows support and packaging.
- **Verification:** I re-checked every Medium finding against the code myself (§3–4 say which), and
  reproduced R2 and the merge break myself. Findings marked "reasoned" were argued from code and not
  executed.
- **Not run:**
  - the operator-stack suites (`make test-remote-mcp`, `make test-acs`, operator mode), which need
    `nsc`;
  - Windows and macOS test runs (Windows was compile-checked with clippy, §1.3);
  - Playwright;
  - `reuse lint`;
  - `PROPTEST_CASES=10000` soaks;
  - real PowerShell.

  The branches' own CI runs cover most of these for each branch on its own (§1.4).

## Appendix B. Reproduce

```bash
# Dry-run merge without touching a working tree (same as git merge --no-ff without conflicts)
W3C=origin/test/security-proptest-suite-20261215
W3A=origin/feat/enterprise-hardening-20261215
HP=origin/feat/homepage-iter2-verified
C1=$(git commit-tree $(git merge-tree --write-tree origin/main $W3C) -p origin/main -p $W3C -m w3c)
C2=$(git commit-tree $(git merge-tree --write-tree $C1 $W3A) -p $C1 -p $W3A -m w3a)
C3=$(git commit-tree $(git merge-tree --write-tree $C2 $HP) -p $C2 -p $HP -m homepage)
git checkout --detach $C3
cargo check --locked --workspace --all-targets --features tui   # E0433 x2 (§1.2)
sed -i 's/^use crate::protocol::{valid_identity, Envelope};$/use crate::protocol::{subjects, valid_identity, Envelope};/' src/router/state.rs

# Gates (each also under `umask 0022` / `umask 0077`, and with NATS_HUB_REQUIRE_BOUND=1 / NATS_HUB_DURABLE=1)
source scripts/dev/lib.sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --features tui -- -D warnings
scripts/dev/sync_plugins.sh --check
scripts/dev/with_stack.sh cargo test --workspace --features tui
scripts/dev/with_stack.sh .venv/bin/python -m pytest -q tests/python
make check-no-storage

# Mutation spot check (revert one fix, run its test, expect FAIL; then git checkout -- <files>)
sed -i 's/^        && identity.len() <= MAX_IDENTITY_LEN$//' crates/client/src/protocol.rs
sed -i 's/^        env\.meta\.timestamp = chrono::Utc::now();$//' src/router/state.rs
sed -i 's/chrono::Duration::seconds(secs.clamp(0, MAX_LOOKBACK_SECS))/chrono::Duration::seconds(secs)/' crates/client/src/analytics.rs
sed -i "s/matches!(c, '.' | '\*' | '>' | ':')/matches!(c, '.' | '*' | '>')/" crates/client/src/wave/ids.rs
# (#2: delete the `if env.meta.channel != channel { … }` block just above the timestamp line)
cargo test --features tui -p nats-hub --lib router::tests::oversize_recipient_is_dropped_not_published
```

**R2 (WS bridge lockout).** Start `hub-server --ws-addr 127.0.0.1:<p> --ws-token <t> --static-dir visualizer`.

1. Open 256 TCP connections. On each, send
   `b"\r\n\r\nGET /ws HTTP/1.1\r\nUpgrade: websocket\r\n"` and keep it open.
2. After 12 s, `GET /index.html` is reset at once. With the leading `\r\n\r\n` removed, the
   sockets are closed at 10 s and nothing is locked.
3. Variant: 256 sockets with `SO_RCVBUF=4096`, each sending `GET /vendor/p5.min.js HTTP/1.1` and
   never reading. This also locks the bridge.
