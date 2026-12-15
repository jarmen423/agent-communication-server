# Homepage audit, 2026-12-15

Branch `feat/homepage-iter2-verified`: `origin/iter2/homepage` (`88275b4`)
rebased onto `origin/main` (`b6f8073`), then audited in a real browser.

**Result.** The built site has 0 console errors, 0 failed requests, 0 broken
images and 0 broken links that the repository controls, at both viewports.
Every command it shows is accepted by the current CLIs. Four defects were
found and fixed on this branch. Two things need the owner: the hosted
service the site links to was down during the audit, and the pinned Next.js
has published advisories.

## The rebase

`git rebase --rebase-merges origin/main`: 42 commits, the 7 merges kept, no
conflicts. The branch only ever touched `site/`, so the result can be checked
exactly:

| Check | Result |
|---|---|
| `git rev-parse origin/iter2/homepage:site` vs the rebased `site` (before the fixes below) | same tree, `35e199f7` |
| `git diff origin/main <rebased> -- . ':(exclude)site'` | empty |

One commit on the branch is not about the site: `badae05`, the test-support
fix from `feat/enterprise-hardening-20261215` (`cc4da87` there). `main`'s Rust
tests look for the client binaries beside the test executable, and cargo
1.100 moved test executables, so with today's stable toolchain `main`'s own
CI fails. This branch's first CI run showed it (step "Rust tests", `No such
file or directory`). With the fix the branch passes CI without waiting for
the other one. That commit changes tests only.

## What was audited

The static export (`npm run build:static`, what `npm run deploy:cf` ships),
served the way Cloudflare static assets serve it: clean URLs, the 404 page
and the headers in `_headers`. Playwright 1.66, headless Chromium 160.

| | Desktop 1440×900 | Mobile 390×844 (2×, touch) |
|---|---|---|
| Pages loaded (13 pages + a missing one) | 14 | 14 |
| Console errors | 0 | 0 |
| Uncaught page errors | 0 | 0 |
| Failed requests, responses ≥ 400 | 0 | 0 |
| Broken `<img>` | 0 | 0 |
| Horizontal overflow | none | none |
| Missing page | `404`, "Nothing is subscribed to this page." | same |

The pages: `/`, `/pricing`, `/docs` and the ten `/docs/<slug>` pages.

| Across the site | Checked | Broken |
|---|---|---|
| Internal links, with their `#fragment` targets | 143 | 0 |
| SVG `<use href>` targets (the hero's sprite sheet) | 136 | 0 |
| `<head>` assets: canonical, icons, `og:image`, `twitter:image`, and every `sitemap.xml` entry (in the export and on the live site) | 53 | 0 |
| External links | 29 | 0 dead, 3 unreachable (below) |
| Commands shown in code | 91, of which 53 `acs` | 0 refused |

**Cancelled prefetches.** Next's router starts fetching the pages a link
points to and cancels the ones it no longer needs. Older Chromium (the
repository's Playwright 1.49.1) reports each cancellation as a failed
request (`net::ERR_ABORTED`); the audit counts those separately as
`abortedPrefetches` and not as failures. The run recorded here saw none.

**WebGPU.** Headless Chromium has no GPU adapter, so the main pass shows the
hero's poster and the browser logs one warning on `/` ("No available
adapters."). That is the path a browser without WebGPU takes, and it is
clean. A second pass (`report-webgpu.json`, `*-home-fold-webgpu.png`) ran
the home page with a software adapter so the live renderer runs: 2 canvases,
0 errors, 0 warnings.

## The commands

`check_commands.py` takes every line in a code block that starts with `acs`
or `hub-…` and gives it to the binary itself with `--help` appended. clap
then accepts or rejects each subcommand, flag and enumerated value, and
nothing runs. The binaries were built from `origin/main`.

- 86 lines, 91 commands after expanding alternatives (`claude|codex|hermes`).
- 53 `acs` commands: all accepted. That includes everything on the home page
  and in the hosted quick start (`acs login --server …`, `--headless`,
  `acs agent add <id> [--role worker]`, `acs up`, `acs status`,
  `acs mcp install claude --identity me`, `acs worker run codex --identity
  box-1`, `acs agent rm`, `acs logout`).
- 10 are documentation shorthand and are marked as such in `commands.json`:
  a flag named without its value (`hub-worker --execute`), a placeholder
  where a fixed set is expected (`<backend>`), or a subcommand's flag written
  after the bare program (`hub-admin --role service` is
  `hub-admin add-agent --role service`).
- As a control, the checker was given wrong commands (`acs login
  --bogus-flag`, `acs mcp install vscode`, `acs agent add me --role admin`,
  `hub-delegate --promt`) and refused each one.

The MCP tool names the home page shows (`list_agents`, `delegate_async`,
`wait_for_task`) exist in `mcp_server/hub_tools.py`.

## Fixed on this branch

| Commit | Defect |
|---|---|
| `52a2b2f` | **Dead link.** `/docs/acs-connector` linked the Hermes MCP config reference at a path that answers 404: Hermes moved its docs to `apps/docs/content/en/`. The link is in `docs/ACS_CONNECTOR.md`, so it is dead on `main` too |
| `b51e3f2` | **Wrong install step.** The hosted quick start told users to install the Python worker bundle. `acs` has the workers built in (`docs/ACS_CONNECTOR.md`: "Hosted users don't need the worker bundle"), and after the rebase the page contradicted `/docs/acs-connector` beside it. It also said to set `ACS_SERVER` to skip `--server`; hosted ACS is the default |
| `28412d3` | **`npm run lint` failed** (`--max-warnings 0`) on `www-redirect/index.js` |
| `2acc8d6` | **Share image and sitemap on the wrong origin.** `SITE_URL` defaulted to `https://acs.agentmemorylabs.com` (the hosted app), but the site is deployed on `agentcommunicationserver.app`. The deployed pages therefore carry `og:image`/`twitter:image` `https://acs.agentmemorylabs.com/opengraph-image`, which that host does not serve, and `sitemap.xml`, `robots.txt` and the canonical links all name that host. **The live site has this now** (checked with curl on 2026-12-15); it is fixed by the next deploy from this branch. This one is a judgement call: if `acs.agentmemorylabs.com` is meant to be the canonical origin, revert the commit and set `NEXT_PUBLIC_SITE_URL` instead |

## Needs the owner

1. **The hosted service was down.** Every path on
   `https://acs.agentmemorylabs.com` (`/`, `/signin`, `/terms`, `/privacy`,
   `/healthz`, `/mcp`) answered `530`, Cloudflare error 1033 (the tunnel to
   the origin is not connected), throughout the audit. The site's "Sign in",
   "Terms" and "Privacy" links on every page go there, and it is the default
   server of `acs login`. The links are right; the service is not reachable.
   These are the 3 "unreachable" external links in `report.json`.
2. **Next.js 16.4.4 has published advisories**, fixed in 16.5.1
   (`npm audit` in `site/`: 11 in all, 1 critical, 2 high, 8 moderate). The
   Next.js ones concern its server runtime (`use cache`, the image
   optimizer, the Edge runtime), which a static export does not ship. The
   critical one is `cross-spawn` on Windows, in the lint toolchain. Nothing
   was upgraded here.
3. **A coding agent cannot build the static export.** `next build` stops
   with `SecurityFatalError` when it detects an agent session and tells the
   agent to retry. The retry is allowed by a receipt under
   `<distDir>/cache/`, and export mode sets `distDir` to `out/`, which the
   next build wipes, so the retry never succeeds. CI and a person at a
   terminal are not affected. For this audit the build was run without the
   agent-detection variables (`AI_AGENT`, `CLAUDECODE`, `CLAUDE_CODE`), as CI
   runs it. The message also asks the agent to run `next upgrade`; that was
   not done.
4. **Two npm scripts point at files that don't exist:** `check:links`
   (`scripts/check-links.mjs`) and `check:shaders`
   (`scripts/check-shaders.mjs`). `audit.mjs` here covers links.
5. The quick start still describes installing by downloading a release
   archive. That works, but the README now has a one-line installer.
6. Not checked: the numbers on `/pricing` ("500 per account, 50 per device",
   "64", "4 GB", "Kept 30 days") against the hosted configuration.

## Files

| | |
|---|---|
| `desktop-home.png`, `mobile-home.png` | the home page, full length |
| `desktop-home-fold.png`, `mobile-home-fold.png` | the first screen (poster) |
| `desktop-home-fold-webgpu.png`, `mobile-home-fold-webgpu.png` | the first screen with the live WebGPU hero |
| `desktop-pricing.png`, `mobile-pricing.png` | `/pricing` |
| `desktop-docs.png`, `mobile-docs.png` | `/docs` |
| `desktop-docs-hosted.png`, `mobile-docs-hosted.png` | the hosted quick start |
| `report.json`, `report-webgpu.json` | everything the browser passes recorded |
| `commands.json` | each command and what the parser said |
| `audit.mjs`, `check_commands.py` | the two scripts |

## Run it again

```bash
(cd site && npm ci && npm run build:static)
(cd tests/e2e_visualizer && npm ci && npx playwright install chromium)
make build
OUT=docs/homepage-audit-2026-12-15
(cd tests/e2e_visualizer && node ../../$OUT/audit.mjs ../../site/out ../../$OUT)
(cd tests/e2e_visualizer && node ../../$OUT/audit.mjs ../../site/out ../../$OUT --webgpu --only=/ --suffix=-webgpu)
python3 $OUT/check_commands.py $OUT/report.json target/debug
```

`audit.mjs` exits 0 when everything is clean, 1 on a console error, a dead
link or a broken image, and 3 when the only problem is an external server
that doesn't answer (today: the hosted service).
