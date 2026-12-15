#!/usr/bin/env node
// Audit the built ACS site (site/out) in a real browser.
//
//   cd site && npm ci && npm run build:static && cd ..
//   cd tests/e2e_visualizer && npm ci && npx playwright install chromium && cd ../..
//   NODE_PATH=tests/e2e_visualizer/node_modules \
//     node docs/homepage-audit-2026-12-15/audit.mjs site/out docs/homepage-audit-2026-12-15
//
// It serves the static export the way Cloudflare static assets do (clean
// URLs, the 404 page, the headers in _headers), then at 1440x900 and 390x844:
// loads every page, records console errors, page errors, failed requests and
// responses >= 400, checks that every image and SVG <use> target loaded,
// collects every link and every command shown in a code block, and takes
// full-page screenshots. Internal links (and their #fragments) are checked
// against the export; external ones over the network (--offline skips them).
// What a page names in its <head> is checked too: the canonical link, the
// icons and the share images, and every entry of sitemap.xml. Those are
// absolute URLs on the production origin, so each must exist in the export
// and, online, answer on the live site.
//
//   --webgpu     run Chromium with a software WebGPU adapter, so the hero's
//                live renderer runs instead of its poster
//   --only=/,/x  audit these routes only
//   --suffix=-x  appended to the report and screenshot names
//   --offline    skip everything that needs the network
//
// An external link is "dead" when its server says the page is gone (4xx) or
// the name doesn't resolve, and "unreachable" when the server itself fails
// (5xx, timeout): the link may be right and the service down.
//
// Writes <out>/report<suffix>.json and <out>/<viewport>-<page><suffix>.png.
// Exits 1 when there is a console error, a dead link or a broken image, and
// 3 when the only problem is an unreachable external server.

import { createServer } from "node:http";
import { createRequire } from "node:module";
import { readFile, readdir, writeFile, mkdir, stat } from "node:fs/promises";
import path from "node:path";

const require = createRequire(path.join(process.cwd(), "/"));
const { chromium } = require("playwright");

const [siteDir, outDir] = process.argv.slice(2).filter((a) => !a.startsWith("--"));
if (!siteDir || !outDir) {
  console.error("usage: audit.mjs <site/out> <output-dir> [--offline]");
  process.exit(2);
}
const OFFLINE = process.argv.includes("--offline");
const WEBGPU = process.argv.includes("--webgpu");
const option = (name) => process.argv.find((a) => a.startsWith(`--${name}=`))?.split("=")[1];
const SUFFIX = option("suffix") ?? "";
const ONLY = option("only")?.split(",");
// A software WebGPU adapter (SwiftShader): what Chrome on a machine with a GPU gets.
const GPU_ARGS = ["--enable-unsafe-webgpu", "--enable-features=Vulkan", "--use-angle=swiftshader",
  "--use-vulkan=swiftshader", "--ignore-gpu-blocklist"];
const ROOT = path.resolve(siteDir);
const VIEWPORTS = [
  { name: "desktop", viewport: { width: 1440, height: 900 } },
  { name: "mobile", viewport: { width: 390, height: 844 }, deviceScaleFactor: 2, isMobile: true,
    hasTouch: true,
    userAgent: "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 " +
      "(KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1" },
];
const SCREENSHOTS = { "/": "home", "/pricing": "pricing", "/docs": "docs", "/docs/hosted": "docs-hosted" };
const TYPES = { ".html": "text/html; charset=utf-8", ".js": "text/javascript", ".css": "text/css",
  ".svg": "image/svg+xml", ".json": "application/json", ".txt": "text/plain; charset=utf-8",
  ".xml": "application/xml", ".woff2": "font/woff2", ".png": "image/png", ".ico": "image/x-icon" };

// ── static server: clean URLs, 404.html, _headers ─────────────────────────
async function headerRules() {
  const rules = [];
  let current = null;
  for (const line of (await readFile(path.join(ROOT, "_headers"), "utf8").catch(() => "")).split("\n")) {
    if (!line.trim() || line.trim().startsWith("#")) continue;
    if (!/^\s/.test(line)) {
      const pattern = line.trim().replace(/[.+?^${}()|[\]\\]/g, "\\$&").replace(/\*/g, ".*")
        .replace(/:[a-z]+/g, "[^/]+");
      current = { test: new RegExp(`^${pattern}$`), headers: [] };
      rules.push(current);
    } else if (current) {
      const [name, ...rest] = line.trim().split(":");
      current.headers.push([name.trim(), rest.join(":").trim()]);
    }
  }
  return rules;
}

async function resolveFile(urlPath) {
  const clean = path.normalize(decodeURIComponent(urlPath)).replace(/^(\.\.[/\\])+/, "");
  const base = path.join(ROOT, clean);
  if (!base.startsWith(ROOT)) return null;
  for (const candidate of [base, `${base}.html`, path.join(base, "index.html")]) {
    const info = await stat(candidate).catch(() => null);
    if (info?.isFile()) return candidate;
  }
  return null;
}

async function serve() {
  const rules = await headerRules();
  const server = createServer(async (req, res) => {
    const urlPath = new URL(req.url, "http://x").pathname;
    const file = await resolveFile(urlPath);
    const target = file ?? path.join(ROOT, "404.html");
    const headers = { "content-type": TYPES[path.extname(target)] ?? "application/octet-stream" };
    for (const rule of rules) {
      if (rule.test.test(urlPath)) for (const [k, v] of rule.headers) headers[k.toLowerCase()] = v;
    }
    res.writeHead(file ? 200 : 404, headers);
    res.end(await readFile(target));
  });
  await new Promise((done) => server.listen(0, "127.0.0.1", done));
  return { server, origin: `http://127.0.0.1:${server.address().port}` };
}

async function pages() {
  const found = [];
  async function walk(dir, prefix) {
    for (const entry of await readdir(dir, { withFileTypes: true })) {
      if (entry.name.startsWith("_") || entry.name === "experiments") continue;
      if (entry.isDirectory()) await walk(path.join(dir, entry.name), `${prefix}/${entry.name}`);
      else if (entry.name.endsWith(".html") && entry.name !== "404.html") {
        const name = entry.name.slice(0, -5);
        found.push(name === "index" ? prefix || "/" : `${prefix}/${name}`);
      }
    }
  }
  await walk(ROOT, "");
  return found.sort();
}

// ── one page in one viewport ──────────────────────────────────────────────
async function auditPage(context, origin, route, viewportName, shots) {
  const page = await context.newPage();
  const result = { route, viewport: viewportName, consoleErrors: [], consoleWarnings: [],
    pageErrors: [], failedRequests: [], abortedRequests: 0, badResponses: [], brokenImages: [],
    links: [], commands: [], horizontalOverflow: 0 };
  page.on("console", (msg) => {
    const entry = { text: msg.text(), location: msg.location()?.url ?? "" };
    if (msg.type() === "error") result.consoleErrors.push(entry);
    else if (msg.type() === "warning") result.consoleWarnings.push(entry);
  });
  page.on("pageerror", (error) => result.pageErrors.push(String(error)));
  page.on("requestfailed", (req) => {
    const error = req.failure()?.errorText ?? "";
    // The page cancelling its own request (Next's router dropping a prefetch
    // it no longer needs) is not a failure. Older Chromium reports those.
    if (error === "net::ERR_ABORTED") result.abortedRequests += 1;
    else result.failedRequests.push({ url: req.url(), error });
  });
  page.on("response", (res) => {
    if (res.status() >= 400) result.badResponses.push({ url: res.url(), status: res.status() });
  });
  const response = await page.goto(origin + route, { waitUntil: "networkidle" });
  result.status = response.status();
  // Scroll through the page so lazy content and scroll-driven effects run.
  await page.evaluate(async () => {
    const step = window.innerHeight;
    for (let y = 0; y < document.documentElement.scrollHeight; y += step) {
      window.scrollTo(0, y);
      await new Promise((r) => setTimeout(r, 60));
    }
    window.scrollTo(0, 0);
  });
  await page.waitForLoadState("networkidle");
  await page.waitForTimeout(400);
  const dom = await page.evaluate(() => {
    const abs = (href) => new URL(href, location.href).href;
    return {
      title: document.title,
      h1: document.querySelector("h1")?.textContent?.trim() ?? null,
      images: [...document.images].map((img) => ({
        src: img.currentSrc || img.src, ok: img.complete && img.naturalWidth > 0, alt: img.alt })),
      uses: [...document.querySelectorAll("use")].map((use) =>
        use.getAttribute("href") ?? use.getAttribute("xlink:href")).filter(Boolean).map(abs),
      links: [...document.querySelectorAll("a[href]")].map((a) => ({
        href: a.getAttribute("href"), url: abs(a.getAttribute("href")),
        text: (a.textContent || a.getAttribute("aria-label") || "").trim().slice(0, 80) })),
      commands: [...document.querySelectorAll("pre, code")].map((el) => el.innerText),
      head: [
        ...[...document.querySelectorAll('link[rel="canonical"], link[rel~="icon"], link[rel="apple-touch-icon"], link[rel="manifest"]')]
          .map((el) => ({ kind: el.rel, url: abs(el.getAttribute("href")) })),
        ...[...document.querySelectorAll('meta[property="og:image"], meta[name="twitter:image"], meta[property="og:url"]')]
          .map((el) => ({ kind: el.getAttribute("property") ?? el.name, url: abs(el.content) })),
      ],
      gpu: { api: Boolean(navigator.gpu), canvases: document.querySelectorAll("canvas").length },
      ids: [...document.querySelectorAll("[id]")].map((el) => el.id),
      overflow: document.documentElement.scrollWidth - window.innerWidth,
    };
  });
  Object.assign(result, { title: dom.title, h1: dom.h1, links: dom.links, commands: dom.commands,
    ids: dom.ids, uses: dom.uses, head: dom.head, gpu: dom.gpu, imageCount: dom.images.length,
    horizontalOverflow: Math.max(0, dom.overflow) });
  result.brokenImages = dom.images.filter((img) => !img.ok);
  if (shots[route]) {
    const file = `${viewportName}-${shots[route]}${SUFFIX}.png`;
    if (route === "/") {
      await page.screenshot({ path: path.join(outDir, `${viewportName}-home-fold${SUFFIX}.png`) });
    }
    if (!WEBGPU) {  // the live hero only differs above the fold
      await page.screenshot({ path: path.join(outDir, file), fullPage: true });
      result.screenshot = file;
    }
  }
  await page.close();
  return result;
}

// ── links ─────────────────────────────────────────────────────────────────
async function checkExternal(url) {
  for (const method of ["HEAD", "GET"]) {
    try {
      const res = await fetch(url, { method, redirect: "follow", signal: AbortSignal.timeout(20000),
        headers: { "user-agent": "Mozilla/5.0 (link check)" } });
      if (res.ok) return { status: res.status, ok: true, final: res.url };
      if (method === "GET") {
        return { status: res.status, ok: false, final: res.url,
          problem: res.status >= 500 ? "unreachable" : "dead" };
      }
    } catch (error) {
      if (method === "GET") {
        const code = String(error.cause?.code ?? error.name ?? error);
        return { status: 0, ok: false, error: code,
          problem: code === "ENOTFOUND" ? "dead" : "unreachable" };
      }
    }
  }
}

async function main() {
  await mkdir(outDir, { recursive: true });
  const { server, origin } = await serve();
  const routes = (await pages()).filter((route) => !ONLY || ONLY.includes(route));
  const browser = await chromium.launch(WEBGPU ? { args: GPU_ARGS } : {});
  const results = [];
  for (const device of VIEWPORTS) {
    const { name, ...options } = device;
    const context = await browser.newContext(options);
    for (const route of routes) results.push(await auditPage(context, origin, route, name, SCREENSHOTS));
    // The 404 page: a path that doesn't exist must say so, without errors of its own.
    const missing = await auditPage(context, origin, "/no-such-page-audit", name, {});
    missing.expected404 = true;
    results.push(missing);
    await context.close();
  }
  await browser.close();

  // Everything a page links to, once.
  const idsByRoute = new Map(results.filter((r) => r.viewport === "desktop").map((r) => [r.route, new Set(r.ids)]));
  const internal = new Map();
  const external = new Map();
  const assets = new Set();
  for (const r of results.filter((x) => !x.expected404)) {
    for (const use of r.uses) assets.add(use);
    for (const link of r.links) {
      const url = new URL(link.url);
      if (url.protocol === "mailto:") continue;
      const bucket = url.origin === origin ? internal : external;
      const key = url.origin === origin ? url.pathname + url.hash : url.href.split("#")[0];
      if (!bucket.has(key)) bucket.set(key, { url: key, from: new Set(), text: link.text });
      bucket.get(key).from.add(r.route);
    }
  }
  const brokenLinks = [];
  for (const [key, link] of internal) {
    const [pathname, hash] = key.split("#");
    const route = pathname.replace(/\/$/, "") || "/";
    const file = await resolveFile(pathname);
    if (!file) brokenLinks.push({ url: key, why: "no such page in the export", from: [...link.from] });
    else if (hash && idsByRoute.has(route) && !idsByRoute.get(route).has(decodeURIComponent(hash))) {
      brokenLinks.push({ url: key, why: `no element with id "${hash}" on ${route}`, from: [...link.from] });
    }
  }
  const brokenAssets = [];
  for (const use of assets) {
    const url = new URL(use);
    if (url.origin !== origin) continue;
    const file = await resolveFile(url.pathname);
    const id = decodeURIComponent(url.hash.slice(1));
    if (!file) brokenAssets.push({ url: use, why: "file missing" });
    else if (id && !(await readFile(file, "utf8")).includes(`id="${id}"`)) {
      brokenAssets.push({ url: use, why: `no id "${id}" in the SVG` });
    }
  }
  // <head>: canonical, icons, share images; and sitemap.xml. Absolute URLs on
  // the production origin: the path must exist in this export (it will be
  // served there once deployed) and, online, answer on the live site now.
  const headAssets = new Map();
  for (const r of results.filter((x) => !x.expected404)) {
    for (const asset of r.head ?? []) {
      const key = `${asset.kind} ${asset.url.split("?")[0]}`;
      if (!headAssets.has(key)) headAssets.set(key, { ...asset, from: new Set() });
      headAssets.get(key).from.add(r.route);
    }
  }
  const sitemap = await readFile(path.join(ROOT, "sitemap.xml"), "utf8").catch(() => "");
  for (const [, loc] of sitemap.matchAll(/<loc>([^<]+)<\/loc>/g)) {
    headAssets.set(`sitemap ${loc}`, { kind: "sitemap", url: loc, from: new Set(["/sitemap.xml"]) });
  }
  const headResults = [];
  const siteOrigins = new Set();
  for (const asset of headAssets.values()) {
    const url = new URL(asset.url);
    if (url.origin !== origin) siteOrigins.add(url.origin);
    const inExport = Boolean(await resolveFile(url.pathname));
    const live = url.origin === origin || OFFLINE ? null : await checkExternal(asset.url);
    headResults.push({ kind: asset.kind, url: asset.url, from: [...asset.from].slice(0, 3),
      pages: asset.from.size, inExport, live: live && { status: live.status, ok: live.ok },
      ok: inExport && (live ? live.ok : true) });
  }
  headResults.sort((a, b) => (a.kind + a.url).localeCompare(b.kind + b.url));
  const externalResults = [];
  if (!OFFLINE) {
    const queue = [...external.values()];
    await Promise.all(Array.from({ length: 6 }, async () => {
      for (let link = queue.pop(); link; link = queue.pop()) {
        externalResults.push({ url: link.url, from: [...link.from], ...(await checkExternal(link.url)) });
      }
    }));
    externalResults.sort((a, b) => a.url.localeCompare(b.url));
  }
  server.close();

  const real = results.filter((r) => !r.expected404);
  const mailto = [...new Set(real.flatMap((r) => r.links.map((l) => l.href)).filter((h) => h.startsWith("mailto:")))];
  const summary = {
    generated: new Date().toISOString(),
    pages: routes.length,
    viewports: VIEWPORTS.map((v) => `${v.name} ${v.viewport.width}x${v.viewport.height}`),
    pageLoads: results.length,
    consoleErrors: results.reduce((n, r) => n + r.consoleErrors.length, 0)
      - results.filter((r) => r.expected404).reduce((n, r) =>
        n + r.consoleErrors.filter((e) => /404/.test(e.text)).length, 0),
    consoleWarnings: results.reduce((n, r) => n + r.consoleWarnings.length, 0),
    pageErrors: results.reduce((n, r) => n + r.pageErrors.length, 0),
    failedRequests: real.reduce((n, r) => n + r.failedRequests.length, 0),
    abortedPrefetches: real.reduce((n, r) => n + r.abortedRequests, 0),
    badResponses: real.reduce((n, r) => n + r.badResponses.length, 0),
    images: real.reduce((n, r) => n + r.imageCount, 0),
    brokenImages: real.reduce((n, r) => n + r.brokenImages.length, 0),
    svgUseTargets: assets.size,
    brokenSvgUseTargets: brokenAssets.length,
    internalLinks: internal.size,
    brokenInternalLinks: brokenLinks.length,
    externalLinks: external.size,
    brokenExternalLinks: externalResults.filter((l) => l.problem === "dead").length,
    unreachableExternalLinks: externalResults.filter((l) => l.problem === "unreachable")
      .map((l) => `${l.status || l.error} ${l.url}`),
    externalChecked: !OFFLINE,
    headAssets: headResults.length,
    brokenHeadAssets: headResults.filter((a) => !a.ok).length,
    siteOrigin: [...siteOrigins],
    webgpu: WEBGPU ? { pagesWithGpuApi: real.filter((r) => r.gpu?.api).length,
      canvases: real.reduce((n, r) => n + (r.gpu?.canvases ?? 0), 0) } : "not available (poster fallback)",
    mailto,
    notFoundPage: results.filter((r) => r.expected404).map((r) => ({ viewport: r.viewport, status: r.status, h1: r.h1 })),
    horizontalOverflow: real.filter((r) => r.horizontalOverflow > 0)
      .map((r) => ({ route: r.route, viewport: r.viewport, px: r.horizontalOverflow })),
  };
  const commands = [...new Set(real.flatMap((r) => r.commands.flatMap((block) => block.split("\n")))
    .map((line) => line.trim()).filter((line) => /^(acs|hub-[a-z]+)\s/.test(line)))].sort();
  const report = { summary, brokenLinks, brokenAssets, external: externalResults, head: headResults,
    commands,
    pages: results.map(({ ids, links, commands: _c, uses, head, ...rest }) => ({ ...rest, linkCount: links.length })) };
  await writeFile(path.join(outDir, `report${SUFFIX}.json`), JSON.stringify(report, null, 2) + "\n");
  console.log(JSON.stringify(summary, null, 2));
  const failed = summary.consoleErrors + summary.pageErrors + summary.failedRequests + summary.badResponses
    + summary.brokenImages + summary.brokenSvgUseTargets + summary.brokenInternalLinks
    + summary.brokenExternalLinks + summary.brokenHeadAssets;
  process.exit(failed ? 1 : summary.unreachableExternalLinks.length ? 3 : 0);
}

main().catch((error) => { console.error(error); process.exit(2); });
