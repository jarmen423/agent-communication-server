#!/usr/bin/env python3
"""Stage the npm packages for `acs` from a directory of release archives.

    packaging/npm/build.py --version v0.0.3 --dist dist --out dist/npm

writes, under --out:

    acs/                 @agentmemorylabs/acs: the launcher (packaging/npm/acs)
    acs-linux-x64/ …     one package per platform, holding the native binary
    manifest.json        what was built, from which archive, with SHA-256 sums

It publishes nothing. `npm pack --dry-run` (or `npm publish`) is run on the
staged directories by whoever calls this: packaging/release/npm_smoke.sh in
the release workflow, tests/python/test_packaging_npm.py locally.

The binaries are taken from the release archives, and an archive is only
used if it matches the SHA256SUMS next to it. Only Apache-2.0 client
binaries can be packaged: `hub-server` and `hub-admin` are BUSL-1.1 and are
refused. Standard library only.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import shutil
import sys
import tarfile
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
TEMPLATE = HERE / "acs"
TARGETS = json.loads((TEMPLATE / "lib" / "targets.json").read_text())
MAIN_PACKAGE = "@agentmemorylabs/acs"
SERVER_BINARIES = ("hub-server", "hub-admin")  # BUSL-1.1: never in an Apache-2.0 package
SEMVER = re.compile(r"^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$")
BIN_NAME = re.compile(r"^(acs|hub-[a-z]+)$")


class BuildError(Exception):
    pass


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def npm_version(label: str) -> str:
    """`v0.0.3` → `0.0.3`; a dry-run label like `v0.0.3-dryrun` is a valid
    prerelease."""
    version = label[1:] if label.startswith("v") else label
    if not SEMVER.match(version):
        raise BuildError(f"{label!r} is not a semantic version (expected vMAJOR.MINOR.PATCH)")
    return version


def expected_sums(dist: Path) -> dict[str, str]:
    """`{file name: sha256}` from dist/SHA256SUMS."""
    sums_file = dist / "SHA256SUMS"
    if not sums_file.is_file():
        raise BuildError(f"{sums_file} is missing: run packaging/release/package.sh checksums")
    sums = {}
    for line in sums_file.read_text().splitlines():
        digest, _, name = line.partition("  ")
        if re.fullmatch(r"[0-9a-f]{64}", digest) and name:
            sums[name] = digest
    return sums


def read_member(archive: Path, member: str) -> bytes | None:
    """The bytes of exactly `member` in a .tar.gz or .zip, or None. Only a
    regular file under that exact name is read, so nothing is ever extracted
    to a path the archive chooses."""
    if archive.name.endswith(".zip"):
        with zipfile.ZipFile(archive) as z:
            try:
                info = z.getinfo(member)
            except KeyError:
                return None
            return None if info.is_dir() else z.read(info)
    with tarfile.open(archive, "r:gz") as t:
        try:
            info = t.getmember(member)
        except KeyError:
            return None
        if not info.isfile():
            return None
        with t.extractfile(info) as f:
            return f.read()


def write(path: Path, data: bytes, mode: int) -> None:
    """Write with an explicit mode: the packages must not depend on the
    umask of the machine that built them."""
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    path.chmod(mode)


def write_json(path: Path, value: dict) -> None:
    write(path, (json.dumps(value, indent=2) + "\n").encode(), 0o644)


def copy_notices(dest: Path) -> None:
    write(dest / "LICENSE", (REPO / "LICENSES" / "Apache-2.0.txt").read_bytes(), 0o644)
    write(dest / "NOTICE", (REPO / "NOTICE").read_bytes(), 0o644)


def stage_platform(target: dict, archive: Path, label: str, version: str, bins: list[str],
                   out: Path) -> dict:
    root = f"nats-hub-{label}-{target['rust']}"
    exe = ".exe" if target["os"] == "win32" else ""
    dest = out / target["package"].split("/")[1]
    files = []
    for name in bins:
        data = read_member(archive, f"{root}/{name}{exe}")
        if data is None:
            raise BuildError(f"{archive.name} has no {root}/{name}{exe}")
        write(dest / "bin" / f"{name}{exe}", data, 0o755)
        files.append({"path": f"bin/{name}{exe}", "bytes": len(data),
                      "sha256": hashlib.sha256(data).hexdigest()})
    package = {
        "name": target["package"],
        "version": version,
        "description": f"The {target['node']} binary of {MAIN_PACKAGE}. "
                       f"Install {MAIN_PACKAGE} instead.",
        "license": "Apache-2.0",
        "homepage": "https://github.com/jarmen423/agent-communication-server#readme",
        "repository": {"type": "git",
                       "url": "git+https://github.com/jarmen423/agent-communication-server.git"},
        "os": [target["os"]],
        "cpu": [target["cpu"]],
        "files": ["bin/", "README.md", "LICENSE", "NOTICE"],
        "preferUnplugged": True,
    }
    if "libc" in target:
        package["libc"] = [target["libc"]]
    write_json(dest / "package.json", package)
    write(dest / "README.md",
          (f"# {target['package']}\n\nThe `{target['rust']}` binary of "
           f"[`{MAIN_PACKAGE}`](https://www.npmjs.com/package/{MAIN_PACKAGE}), built from "
           f"`{archive.name}` of release `{label}`. Install `{MAIN_PACKAGE}`; npm picks "
           "this package for your platform.\n\nApache-2.0.\n").encode(), 0o644)
    copy_notices(dest)
    return {"package": target["package"], "dir": dest.name, "target": target["rust"],
            "archive": archive.name, "archive_sha256": sha256(archive), "files": files}


def stage_main(version: str, bins: list[str], out: Path) -> dict:
    dest = out / "acs"
    for src in sorted(TEMPLATE.rglob("*")):
        if src.is_file():
            write(dest / src.relative_to(TEMPLATE), src.read_bytes(), 0o644)
    for name in bins:
        write(dest / "bin" / f"{name}.js",
              f'#!/usr/bin/env node\n"use strict";\nrequire("../lib/launch.js")("{name}");\n'
              .encode(), 0o755)
    package = json.loads((TEMPLATE / "package.json").read_text())
    package["version"] = version
    package["bin"] = {name: f"bin/{name}.js" for name in bins}
    # Exact versions: a launcher only ever runs the binary it was released with.
    package["optionalDependencies"] = {target["package"]: version for target in TARGETS}
    write_json(dest / "package.json", package)
    copy_notices(dest)
    return {"package": MAIN_PACKAGE, "dir": "acs", "bins": bins}


def build(label: str, dist: Path, out: Path, bins: list[str], allow_missing: bool) -> dict:
    version = npm_version(label)
    for name in bins:
        if name in SERVER_BINARIES:
            raise BuildError(f"{name} is BUSL-1.1 server software and can't go in an "
                             "Apache-2.0 npm package")
        if not BIN_NAME.match(name):
            raise BuildError(f"{name!r} is not a binary name")
    if "acs" not in bins:
        raise BuildError("the package is acs: --bins must include acs")
    sums = expected_sums(dist)
    if out.exists():
        shutil.rmtree(out)
    platforms, missing = [], []
    for target in TARGETS:
        archive = dist / f"nats-hub-{label}-{target['rust']}.{target['archive']}"
        if not archive.is_file():
            missing.append(target["rust"])
            continue
        if sums.get(archive.name) != sha256(archive):
            raise BuildError(f"{archive.name} does not match SHA256SUMS; refusing to package it")
        platforms.append(stage_platform(target, archive, label, version, bins, out))
    if missing and not allow_missing:
        raise BuildError("no release archive for " + ", ".join(missing) +
                         " (--allow-missing stages the others, for a local test)")
    if not platforms:
        raise BuildError(f"no release archive for {label} in {dist}")
    manifest = {"version": version, "release": label, "main": stage_main(version, bins, out),
                "platforms": platforms, "missing": missing,
                "publishable": not missing}
    write_json(out / "manifest.json", manifest)
    return manifest


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("--version", required=True, help="release label, e.g. v0.0.3")
    p.add_argument("--dist", required=True, type=Path,
                   help="directory with the release archives and SHA256SUMS")
    p.add_argument("--out", required=True, type=Path, help="directory to stage into (replaced)")
    p.add_argument("--bins", default="acs",
                   help="comma-separated binaries to ship (default: acs). Each client CLI "
                        "adds 5 to 8 MB per platform")
    p.add_argument("--allow-missing", action="store_true",
                   help="stage whatever platforms have an archive instead of failing")
    args = p.parse_args(argv)
    try:
        manifest = build(args.version, args.dist, args.out,
                         [b for b in args.bins.split(",") if b], args.allow_missing)
    except (BuildError, OSError, tarfile.TarError, zipfile.BadZipFile) as e:
        print(f"npm build: {e}", file=sys.stderr)
        return 1
    built = ", ".join(entry["dir"] for entry in manifest["platforms"])
    print(f"staged {MAIN_PACKAGE}@{manifest['version']} + {built} in {args.out}"
          + ("" if manifest["publishable"] else f" (NOT publishable: no {manifest['missing']})"))
    return 0


if __name__ == "__main__":
    sys.exit(main())
