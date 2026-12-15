"use strict";
// Which package carries the native binaries for a platform, and where a
// binary is inside it. packaging/npm/build.py reads the same table from
// targets.json, so the two can't drift.

const path = require("node:path");
const TARGETS = require("./targets.json");

/** Node's platform-arch key, or `linux-<arch>-musl` on a musl libc. */
function platformKey(platform = process.platform, arch = process.arch, musl = isMusl(platform)) {
  return `${platform}-${arch}${platform === "linux" && musl ? "-musl" : ""}`;
}

/** True on a Linux whose libc is not glibc (Alpine). The binaries need glibc. */
function isMusl(platform = process.platform) {
  if (platform !== "linux") return false;
  try {
    return !process.report.getReport().header.glibcVersionRuntime;
  } catch {
    return false; // can't tell: let the binary speak for itself
  }
}

/** The target entry for a platform key, or undefined when there is no build. */
function targetFor(key = platformKey()) {
  return TARGETS.find((target) => target.node === key);
}

function supported() {
  return TARGETS.map((target) => target.node).join(", ");
}

/**
 * Absolute path of the native binary `name` for this platform.
 * `resolve` is `require.resolve` (a parameter so tests can stand in for it).
 */
function binaryPath(name, { key = platformKey(), resolve = require.resolve } = {}) {
  const target = targetFor(key);
  if (!target) {
    throw new Error(
      `there is no prebuilt binary for ${key} (supported: ${supported()}). ` +
        "Build from source instead: https://github.com/jarmen423/agent-communication-server#local-development-from-source"
    );
  }
  const file = name + (target.node.startsWith("win32-") ? ".exe" : "");
  let manifest;
  try {
    manifest = resolve(`${target.package}/package.json`);
  } catch {
    throw new Error(
      `the package ${target.package} is not installed. It carries the ${key} binary and is an ` +
        "optional dependency of @agentmemorylabs/acs: reinstall without --omit=optional " +
        "(or --no-optional), and check that the registry you install from mirrors it"
    );
  }
  return path.join(path.dirname(manifest), "bin", file);
}

module.exports = { TARGETS, binaryPath, isMusl, platformKey, supported, targetFor };
