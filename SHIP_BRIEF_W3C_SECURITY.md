# Ship brief — W3C: adversarial security audit + property-based test suite

Branch `test/security-proptest-suite-20261215` (off `origin/main` b6f8073), pushed, **not merged**.
Worker W3C-FUZZ, 2026-12-15.

## 1. What this branch does

1. Audited every trust boundary: router and subjects, query-API authz, storage, orchestrator,
   locks, WS bridge, durable delivery, `hub-admin` ACLs, the `acs` connector, the remote MCP
   endpoint and the dev OAuth/NATS-JWT stub. Four parallel audits; every finding below was
   re-verified, most of them reproduced.
2. Fixed every concrete bug found, one commit per bug, each with a regression test that fails on
   the previous code (last column).
3. Added deterministic, seed-reproducible `proptest` suites that run inside `cargo test --workspace`
   (256 cases, fixed seed, ~10 s in total). They also pass `PROPTEST_CASES=10000` soak runs.
   - They found three bugs nobody had reported: #10b, #13 and #15.
   - On `main` they reproduce three known ones: #3 through the API fuzz harness, #5 through wave-id
     injectivity, and A2 through the credential-file round trip.

## 2. Findings and fixes

Severity is for a hub with per-identity credentials (`--require-bound-identity`) unless noted.
"Any agent" means any authenticated, bound, non-admin identity.

| # | Sev | Where | Bug | Fix commit | Regression test / evidence |
|---|---|---|---|---|---|
| 1 | **High** | router | `meta.to` had no length cap. One DM to a 5 KB identity made the router publish `channel.inbox.<5 KB>`. That line is longer than NATS's 4096-byte `max_control_line`, so nats-server closes hub-server's connection, which the router, query API and orchestrator all share. Under `--durable` the message is redelivered forever (`max_deliver=-1`). Any agent can trigger it. | `32bdf24` | `router::tests::oversize_recipient_is_dropped_not_published`; live `tests/hostile_routing_live.rs`. Pre-fix: 2 hub-server connections closed with "Maximum Control Line Exceeded" in 10 s. |
| 2 | **High** | router (durable) | Legacy `hub.send.*` routed by the payload's `meta.channel` instead of the subject. A space in the channel made publishes fail, and the message was NAKed forever. Each such message pins one of the shared router consumer's 1000 `max_ack_pending` slots, so enough of them stop routing on every hub-server (permissive hubs). Bound channels could also carry `*`, `>` or control bytes, so the router republished to literal wildcard subjects. | `aee47e6` | `legacy_send_routes_by_subject_not_meta_channel`, `destinations_are_always_literal_subjects`; live test: 2 messages stuck on the router consumer pre-fix, 0 after. |
| 3 | **High** | query API | `stats.*` `secs` and `agent.find` `alive_within_secs` overflowed chrono and panicked. The listener treated the panic as fatal (`done?`), so one request ended all `hub.api.>` service until restart. Any agent. | `19a56ee` | `api_hostile_inputs::out_of_range_lookback_windows_do_not_panic` (panicked in chrono); the API fuzz reproduces it in 256 cases. |
| 4 | **High** | `wave.create` | The write-scope overlap check was quadratic and ran on the async runtime. One 1 MB request (1000 tasks × 110 scopes) cost ~445 s of CPU. Any agent. | `ef926df` | `large_disjoint_scope_sets_validate_quickly`: more than 60 s (killed) pre-fix, ms now. Differential property vs the pairwise definition. |
| 5 | Medium | storage / waves | Task records were keyed `<wave>:<task>` while ids could contain `:`. Wave `V:lint` with task `rust` overwrote wave `V`'s task `lint:rust`, so the attacker became its worker and could report a forged result. Any agent. | `934a959` | `tests/waves.rs::colliding_task_keys_never_return_another_waves_task` (returned the attacker's row). Property `wave_and_task_ids_join_injectively` finds `w="-", t="::"` on main's validator. |
| 6 | Medium | waves / workers | Session ids `<wave>--<task>` were ambiguous: `a-`/`b` and `a`/`-b` are both `a---b`. Workers reuse in-memory sessions by id, so a session could carry over between waves. | `934a959` | `wave::ids::tests::session_ids_are_unambiguous`, same property. |
| 7 | Medium | `session.create` | Any agent could create `<wave>--<task>` before the orchestrator did (wave ids are public). The worker then saved the task's `backend_ctx` into the squatter's record, and after a worker restart the squatter could resume the victim task's conversation. | `4a579f3` | `api_sessions_cannot_claim_wave_task_session_ids`. Found independently by two auditors. |
| 8 | Medium | `wave.create` | Caller-supplied `metadata.dispatch_ids` were trusted, so an agent could get hub-orchestrator to cancel another user's running wave task. | `44ec069` | `callers_cannot_plant_orchestrator_dispatch_ids`. |
| 9 | Medium | router / history | `meta.timestamp` was set by the sender. A 2099 timestamp pinned rows above everyone's history; 1000 identical timestamps stalled the scoped paging cursor, so non-admin `history.query` returned nothing older. | `2122212` | `router_clock_dates_every_routed_envelope`. |
| 10 | Low-Med | file locks | Path aliases dodged conflicts: `src/../src/main.rs`, `src//main.rs`, `src\main.rs`, and `src//` as a directory lock. **10b:** a property later found the normalization wasn't idempotent (`"/ \"`). | `9378b15`, `5fddfb1` | `locks::tests::path_normalization`; Python mirror parity test; properties `lock_path_aliases_normalize_alike` and `lock_paths_normalize_canonically`. |
| 11 | Low | WS bridge | No pre-auth timeout and no connection cap, so idle unauthenticated sockets could exhaust FDs, and the accept loop spun on EMFILE. | `4620904` | `ws_bridge::tests::request_heads_must_arrive_in_time`. |
| 12 | Low | `envelope.get` | A missing id returned `ok/null`, but another pair's DM returned "not found", so DM existence leaked. | `7227d00` | `envelope_get_does_not_reveal_which_dms_exist`. |
| 13 | Low (defence) | router | Malformed `hub.pub.a.` fell through to the legacy path with a self-asserted sender. NATS doesn't deliver it today. Found by the routing property. | `fd81843` | `malformed_send_subjects_are_never_legacy_sends`. |
| 14 | Low (operator) | retention | An out-of-range `--retention-days` became a zero age and deleted every unprotected row; `1e8` days panicked the pruner. | `391e515` | `out_of_range_retention_ages_keep_everything` (`Duration::MAX` pruned rows). |
| 15 | Low | WS bridge | `normalize_origin` wasn't idempotent (`http://:`, `http://::`). Not an allowlist bypass. Found by property. | `d51da05` | `normalize_origin_canonicalizes` + property. |
| 16 | Low | remote MCP | A `payload: ["x"]` on a task channel permanently broke `get_task_result`/`cancel_task` for that task. Same-tenant member. | `99c5326` | `tests/python/test_remote_mcp_hardening.py`. |
| 17 | Low | remote MCP | No JWKS fetch throttle while no key was loaded: 25 requests caused 25 fetches. | `99c5326` | same file. |
| 18 | Info→fix | remote MCP | Id patterns accepted a trailing `\n`; `close_session` had no pattern, so `x.inbox.>` reached a publish. | `99c5326` | same file. |
| 19 | Low (dev) | stub CP | A CIMD fetch decompressed unbounded input (199 KiB gzip → +416 MiB) and its timeout was per read. | `320ba26` | `tests/python/test_stub_cp_hardening.py`. |
| 20 | Low (dev) | stub CP | Re-registering a revoked identity name revived its OAuth grants. | `320ba26` | same file. |
| 21 | Low (dev) | stub CP | `"alice\n"` passed the identity regex (`$` matches before a trailing newline), so it was minted as a second identity. | `32bdf24` | `test_trailing_newline_is_not_a_new_identity`. |

### 2.1 `acs` connector

| # | Sev | Bug | Fix commit | Regression test / evidence |
|---|---|---|---|---|
| A1 | Medium (macOS) | Identities that differ only in case share one credential file on case-insensitive APFS. `acs agent add bot` then `Bot` replaced or deleted bot's seed; afterwards `bot.creds` authenticated as `Bot`. | `3d3ce09` | `add_refuses_an_identity_that_differs_from_a_configured_one_only_in_case`, `add_never_replaces_an_existing_credential_file` |
| A2 | Low | A JWT from the control plane was stored verbatim. Newlines in it injected a second seed block, which `seed()` and the hub client's `credentials_auth` then read, bricking the identity. `name` wasn't checked. | `3d3ce09`, `9a8f372` (refuse only a `name` that differs) | `refresh_refuses_a_jwt_that_would_add_a_seed_block`, `refresh_refuses_a_jwt_issued_to_another_identity`; the property `written_credentials_read_back_exactly` shrank to JWT `"\n"` before the fix |
| A3 | Low (local) | systemd unit injection through control characters in `ACS_HOME`, and `$` substitution in `ExecStart=`. | `3e3ca7c` | `up_refuses_a_state_directory_that_would_add_unit_directives` (unit contained `ExecStartPre=/bin/false` before), `exec_start_keeps_a_dollar_literal` |
| A4 | Low | `HTTP_PROXY`/`ALL_PROXY` received tokens and the service key in cleartext for `http://127.0.0.1` control planes. | `3e3ca7c` | `login_to_a_loopback_control_plane_never_goes_through_a_proxy` |
| A5 | Low | `now + expires_in` overflowed and panicked in debug; device-code interval and lifetime were unbounded. | `3e3ca7c` | `login_accepts_a_token_lifetime_that_would_overflow` (exit 101 before), `device_login_bounds_the_link_lifetime_the_server_sends` |
| A6 | Low | `tenants::normalize` was O(n²): a 40k-entry list cost 32 s of CPU under the operation lock. | `4a24130` | `normalize_refuses_an_oversized_tenant_list` |

Not fixed in `acs`, because W3A's Windows rework rewrites `exec.rs`/`worker.rs`:
- `acs exec`/`env` don't strip `NATS_TLS_INSECURE`/`NATS_CA_FILE`/… or `ACS_SERVICE_KEY` (low).
- Renewal is anchored to absolute `expires_at`, so it is sensitive to clock skew, and a 401 doesn't force a refresh (low).
- Server strings (`verification_uri_complete`, `nats_url`) are printed raw, so terminal escape sequences pass through (low).
- Binaries next to `acs` in a shared directory are trusted (low, local).

### 2.2 Not fixed (documented, with reasons)

- **Amplification without per-caller limits.** The API listener has no concurrency cap. A scoped
  `history.query` over-fetches 1000 full rows, even with `limit:1`. `wave.list` makes 2 DB queries
  per wave. The lock sweep loads every lock. These are design-level; W3A's branch adds
  per-identity limits to the remote MCP endpoint, and the same idea is needed for `hub.api`.
- **Retention protection is unbounded.** An unspawned wave protects `wave.<id>.*` history forever.
  Bounding it is a policy decision.
- **WS handshake deadline beyond 4 KiB heads.** A client that sends a head larger than 4 KiB and
  then stalls still reaches the tungstenite handshake with no deadline. The fix belongs in
  `ws_bridge/ws.rs`, which W3A is reworking.
- **Worker-side cancel matching.** Workers could also require a cancel's `wave_id`/`session_id`
  to match the turn (defence in depth for #8).
- **Payload floats.** serde_json's default parser can move an extreme f64 by one ulp per
  decode/encode hop through the router. Enabling serde_json's `float_roundtrip` feature would make
  this exact. It is benign for this hub.
- **Dev stub, further gaps:** DNS-rebinding/IDNA/NAT64 gaps in the CIMD SSRF guard (blind probing
  only, https with certificate checks), unbounded request bodies and some 500s on 10,000-deep JSON,
  and a reused authorization code not revoking its tokens.
- **Lock paths: no case or Unicode normalization**, deliberately: it would make distinct files
  conflict on case-sensitive filesystems.
- **Remote MCP, operator misconfiguration.** `mcp_remote/pool.py` connects with `connect_nats`,
  which honours `NATS_CREDENTIALS_FILE`/`NATS_NKEYS_SEED`. Run under `acs exec`, every
  per-identity connection would authenticate as that one identity. W3A rewrites `pool.py`; the fix
  is to call `nats.connect` with only the per-identity callbacks.
- **Remote MCP, OAuth info items:**
  - revoked access-token ids are kept only in memory;
  - the endpoint doesn't reject reserved identity names in tokens or check the token `typ`;
  - `docs/REMOTE_MCP.md`/`HOSTED_PLAN.md` still say CIMD has no SSRF guard (W3A edits
    REMOTE_MCP.md).
- **`acs`, local-input items (info):**
  - a non-UTF-8 `ACS_PYTHON` path panics `acs mcp install` (`install.rs:100`, which W3A edits);
  - `yes`/`no`-style values are YAML-1.1-typed in the Hermes config (no injection);
  - `down()` trusts a stale `daemon.pid` when the lock is busy.

## 3. Invariants proved by property tests

All suites use one shared helper, `crates/client/tests/prop_support/mod.rs`. It is included by path
from the server's unit and integration tests and provides:
- the configuration: `RngSeed::Fixed(0x5EC0_DE00_0000_0001)`, 256 cases, no failure persistence;
  `PROPTEST_CASES` and `PROPTEST_RNG_SEED` override it;
- hostile generators: identities with an injected wildcard, separator, control, bidi or
  confusable character, over-long tokens, arbitrary Unicode, nested JSON with extreme numbers;
- an independent NATS wildcard matcher.

| Suite (file) | Property | What it proves |
|---|---|---|
| `crates/client/tests/prop_protocol.rs` | `valid_identity_is_exactly_the_grammar` | Identities are exactly `[A-Za-z0-9_-]{1,128}`. |
| | `injected_characters_never_pass_as_identities` | No `.`, `*`, `>`, whitespace, control, quote, `/`, `\`, `:`, bidi/zero-width or confusable character (Cyrillic `о`, fullwidth `Ａ`, dotless `ı`) survives anywhere in an identity. |
| | `identity_subjects_stay_in_their_namespace` | Every identity-derived subject is literal, with the identity as one token at its fixed position. `hub.pub.<a>.>` and `_INBOX.<a>.>` never cover another identity's subjects. |
| | `literal_subjects_are_exactly_the_grammar` | The router's destination check equals its grammar: no whitespace (NATS framing) and no wildcard tokens. |
| | `envelope_decoding_is_total` | Decoding arbitrary bytes never panics, and the result re-encodes stably. |
| | `hostile_envelopes_decode_and_sanitize` | Any `origin` shape decodes without dropping the message, string fields are kept, and `reported` stays within its caps. |
| | `reported_is_capped_and_idempotent`, `origin_decoding_keeps_only_strings` | Provenance sanitising is total, capped and idempotent. |
| | `message_ids_are_bounded_printable_ascii`, `task_channels_never_address_inboxes` | Refusal channels are literal `task.<x>` / `wave.<w>.task.<t>` subjects, never an inbox. |
| `crates/client/tests/prop_wave_locks.rs` | `accepted_ids_are_single_safe_tokens`, `wave_and_task_ids_join_injectively` | `<wave>--<task>` and `<wave>:<task>` split back into exactly one accepted pair. **Fails on main's validator.** |
| | `scope_overlap_matches_the_pairwise_definition` | Differential test: the linear overlap check equals the old O(n²) definition. |
| | `accepted_task_lists_are_sound` | An accepted list has unique ids, known non-self dependencies, an acyclic graph (independent Kahn model) and disjoint scopes. |
| | `lock_paths_normalize_canonically`, `lock_path_aliases_normalize_alike`, `lock_overlap_is_symmetric_and_dirs_cover_children`, `lock_channels_are_literal_for_any_scope` | Lock paths: a canonical fixed point, alias-proof, symmetric overlap, literal channels. **Found #10b.** |
| | `lookback_windows_are_total` | `secs_ago` is total over i64 and stays in bounds. |
| `src/router/routing_props.rs` | `routed_envelopes_obey_the_routing_contract` | For hostile subjects and envelopes, the router either drops the message or publishes a literal `channel.*` subject. DMs go only to the inbox of a valid `meta.to`; from/channel/origin.identity come from the subject; no forged trusted provenance survives; router time; valid ids; the wire bytes equal the routed envelope, within the payload limit. **Found #13 and the float-ulp observation.** |
| | `require_bound_drops_every_legacy_send` | With `--require-bound-identity`, only bound subjects route, and only as their identity. |
| | `registry_only_holds_subject_bound_identities` | Register/presence only ever record a valid identity, and on a bound subject only the subject's identity. |
| `tests/prop_query_api.rs` | `api_callers_come_only_from_the_subject` | The caller identity comes only from `hub.api.<id>.<op>`. A strict hub never accepts a legacy call. |
| | `write_ops_are_classified_conservatively` | Every wave/session/lock op outside the read lists, and every backup op, is a write. |
| | `foreign_requests_never_leak_or_touch_another_users_records` | Fuzz harness, cross-user isolation (the hub's tenant/room boundary within one tenant). Arbitrary ops and params from a bound non-admin or anonymous legacy caller never panic, never return another user's DM/wave/session content, and never change those records. 10,000-case soak clean. **Reproduces #3 on main.** |
| `tests/prop_delivery.rs` | `replays_never_pass_as_fresh_sends`, `router_msg_ids_are_injective`, `destinations_map_to_the_stream_that_captures_them` | Durable replay defence; dedupe ids can't collide across senders; streams capture what `stream_for` claims. |
| | `static_paths_never_escape_the_root` | Raw, encoded, double-encoded and overlong `..`, `\`, NUL, absolute paths and an outward symlink never resolve or canonicalize outside the static root. |
| | `origin_normalization_is_idempotent` | **Found #15.** |
| `src/bin/hub_admin/acl_props.rs` | `permissions_never_cover_another_identity` | For any minted identity, role and allowed extra channels, no publish or subscribe permission covers another identity's sends, register/presence (except the service role, by design), API, delivery attach, inbox, reply inbox or JetStream consumer/ack subjects. Agents can never publish to `channel.*`. |
| | `accepted_channels_are_literal_and_never_inboxes`, `rendered_secrets_stay_inside_their_quotes` | ACL channels are safe, and secrets can't break out of `users[]` quoting. |
| `crates/acs/src/**` (unit) | `retry_delay_*`, `control_plane_urls_follow_the_transport_rule`, `requests_keep_the_control_plane_origin` | The control-plane URL rule (HTTPS, or HTTP only to literal loopback, with no userinfo/query/fragment), checked against an independent parser; the request origin never changes. |
| | `rfc3339_is_total_and_exact`, `written_credentials_read_back_exactly`, `jwt_shaped_credentials_are_written` | Credential files round-trip exactly; no injected seed block. **Found A2.** |
| | `quoted_values_stay_one_literal_word` | `acs env` output can't break out of POSIX quoting. |
| | `slugs_are_single_plain_path_components`, `normalized_tenants_are_valid_and_unique_ignoring_case`, … | Tenant slugs can't traverse paths, and duplicates (ignoring case) are refused. |
| | `accepted_identities_stay_in_the_creds_directory`, `providers_follow_the_control_plane_rule` | Identity → path mapping stays in `creds/`. |
| | `reconcile_is_total_and_keeps_the_newer_credential` | Migration never panics on arbitrary bytes. |
| | `unit_values_stay_inside_their_directives`, `plist_values_cannot_leave_their_element` | systemd/launchd rendering can't add directives (checked with a small systemd parser). **Found A3.** Mutation check: 21 of 22 injected bugs caught. |

## 4. Verification

All runs were on this devbox: 4 cores, rustc/cargo 1.100, nats-server 2.15, Python 3.12. Suites ran under
`scripts/dev/with_stack.sh` (private nats-server + hub-server) unless noted.

| Gate | Result |
|---|---|
| `cargo fmt --all -- --check` | ✅ |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✅, also with `--features tui` |
| `cargo test --workspace --features tui` (default mode) | ✅ **582 passed, 0 failed**, 3 ignored |
| `PROPTEST_CASES=5000 cargo test --workspace --features tui` | ✅ 582 passed, 0 failed; all **50 property tests** pass |
| `PROPTEST_CASES=10000` soak of every property target | ✅ 50/50: 27 integration properties (103 s), router (25 s), hub-admin ACL (14 s), acs (72 s); the API fuzz alone ran 10,000 foreign requests |
| `pytest tests/python` | ✅ **696 passed, 0 failed**, 40 skipped |
| `--require-bound-identity` (= `make test-bound`) | ✅ Rust 582/0; pytest 697 passed, 39 skipped |
| `--durable` (= `make test-durable`) | ✅ Rust 582/0; pytest 696 passed, 40 skipped |
| `make test-manifest` (bound, and bound + durable) | ✅ Rust 39/39 and pytest 51/51, each mode |
| Final `HEAD` `9a8f372` re-run (fmt, clippy ×2, default-mode suite) | ✅ all clean; 582 passed, 0 failed, 3 ignored |
| `make check-no-storage` (client targets and server lib without SurrealDB) | ✅ |

**Test counts.**

| Suite | `origin/main` (this toolchain) | This branch |
|---|---|---|
| Rust | 503: 476 passed, **24 failed**, 3 ignored | 585: 582 passed, 3 ignored |
| Python | 671 | 736 (+65) |

- The 24 Rust failures on `main` were all one test-harness bug: `client_bin()` under cargo 1.100's build layout, fixed by the cherry-picked `7e4b9cd`.
- Rust grew by 82 tests: 50 property tests plus about 30 regression tests.
- The 40 pytest skips need an environment this box doesn't provide: the manifest stack (run separately above), the operator-mode stack (`nsc` is not installed), or another platform.

**Not run on the devbox, but run by GitHub CI.** `make test-remote-mcp` and `make test-acs` need the
operator stack, which needs `nsc`; `reuse lint` isn't installed here. CI on the pushed branch
(`b65831a`, runs 49638953909 / 49638953846 / 49638953871) is **green**: every `ci` step passed,
`plugins` passed, and the `release` dry run built linux x86_64/arm64 and macOS arm64 and passed the
checksum + install smoke test. The `ci` steps:
- REUSE licensing, fmt, build;
- Rust and Python suites in default, bound and durable modes;
- manifest writer + accept policy;
- the Playwright visualizer + bound-TUI smoke test;
- operator mode (pinned nsc, scoped JWTs, tenants, credential lifecycle);
- the remote MCP e2e (OAuth, two replicas);
- the ACS connector e2e (real credential expiry);
- no-storage.

**Reproduce:**
- `scripts/dev/with_stack.sh cargo test --workspace --features tui`
- add `PROPTEST_CASES=10000` for a soak, and `PROPTEST_RNG_SEED=<u64>` to explore another sequence (the default seed is fixed, so failures reproduce exactly).

## 5. Behaviour changes (release notes)

- Identities are `[A-Za-z0-9_-]{1,128}`; `refocus-iteration-2.md` §4.1 still says `+`, which is an
  orchestrator-owned file. The Rust, Python and stub validators agree, and tests check that.
- The router drops sends whose destination is not a literal subject of 1024 bytes or less made of
  printable ASCII: channel names with `*`, `>`, control bytes or non-ASCII characters. Every
  in-repo client complies. New metric: `nats_hub_router_invalid_subject_dropped_total`.
- Legacy `hub.send.<ch>` sends now go to `<ch>`, as documented, not to the payload's `meta.channel`.
- `meta.timestamp` is now the router's time.
- Wave and task ids may not contain `:` and may not start or end with `-`. Limits: 1000 tasks per
  wave, 1024 scopes per task, 1024 bytes per scope.
- API-created session ids must be `[A-Za-z0-9_-]{1,128}` without `--`.
- Lock paths are canonicalized: `..` is resolved, paths that climb out of the root are refused,
  `\` counts as `/`, and each segment is trimmed.
- In remote MCP / MCP readers, a correlated message whose payload is not a JSON object is no longer
  taken as a task result.

## 6. Coordination with W3A (`feat/enterprise-hardening-20261215`)

- To make the required gates pass, two of W3A's commits are cherry-picked unchanged:
  `cc4da87` (tests under cargo 1.100's build layout) → `7e4b9cd`, and `15f327d` (clippy `-D warnings`)
  → `4abce70`. The hunks are identical, so they merge cleanly.
- Router fixes were placed outside the hunks W3A rewrites. `git merge-tree --write-tree` between
  this branch and W3A's reports **no conflicts** (checked after the final commit).
- The proptest dev-dependency is at the end of `crates/client/Cargo.toml`, because W3A adds a Windows
  dependency block where it first went.

## 7. Rollback plan

- Everything is on an unmerged branch. To abandon it, don't merge it; nothing is deployed.
- Every fix is its own commit with no data migration, so any one of them can be reverted with
  `git revert <sha>`. The suites in §3 then flag the matching invariant, and the per-fix regression
  test fails, which is expected.
- Three changes alter wire or API behaviour (§5): router timestamps (#9), literal destination
  subjects (#2), and the id rules (#5–#7, #1). If a deployed client breaks:
  - revert `2122212` to restore sender timestamps;
  - revert `aee47e6` to restore wildcard/Unicode channel acceptance. This re-opens the durable
    poison-message DoS.
- Persisted data is not rewritten:
  - Old waves with `:`/edge-dash ids keep running. Only creating or spawning new pending ones is
    refused.
  - Old wave-task rows that could collide are no longer returned for the wrong wave.
  - Old lock rows keep their stored paths. New acquires compare normalized paths.
- The proptest dev-dependency affects test builds only. Removing `crates/*/tests/prop_*`,
  `src/router/routing_props.rs`, `src/bin/hub_admin/acl_props.rs`, `tests/prop_*` and the three
  manifest lines takes it out.
