"""Distribution packaging, as dry runs: release archives, the npm packages
and the Homebrew formula.

Everything is built from a fake release (shell-script "binaries") with the
scripts the release workflow uses. Nothing is published and nothing is
downloaded: npm installs from the packed tarballs with the network off.
test_packaging_launcher.py covers the npm launcher's behaviour.
"""
import hashlib
import importlib.util
import json
import os
import re
import shutil
import subprocess
import tarfile
import zipfile
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[2]
PACKAGE = REPO / "packaging/release/package.sh"
NPM_BUILD = REPO / "packaging/npm/build.py"
NPM_SMOKE = REPO / "packaging/npm/smoke.sh"
RENDER = REPO / "packaging/homebrew/render_formula.py"
FORMULA = REPO / "Formula/acs.rb"
VERSION = "v9.9.9"
UNIX_TARGETS = ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "aarch64-apple-darwin")
WINDOWS_TARGET = "x86_64-pc-windows-msvc"
BINARIES = ("acs", "hub-delegate", "hub-watch", "hub-server", "hub-admin")

pytestmark = pytest.mark.skipif(shutil.which("bash") is None, reason="needs bash")


def _load(path: Path, name: str):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def run(cmd, **kwargs):
    return subprocess.run([str(c) for c in cmd], capture_output=True, text=True, timeout=180,
                          cwd=REPO, **kwargs)


def make_release(tmp: Path, targets=UNIX_TARGETS + (WINDOWS_TARGET,), umask=None) -> Path:
    """dist/ with one archive per target, the remote bundle and SHA256SUMS."""
    unix, windows = tmp / "bins", tmp / "winbins"
    unix.mkdir()
    windows.mkdir()
    for name in BINARIES:
        script = unix / name
        script.write_text(f'#!/bin/sh\n[ "$1" = --version ] && echo "{name} 9.9.9" && exit 0\n'
                          f'echo "{name} $*"\n')
        script.chmod(0o755)
        (windows / f"{name}.exe").write_bytes(b"MZ fake " + name.encode())
    (unix / "hub-server.d").write_text("cargo dep-info: not packaged\n")
    (windows / "acs.pdb").write_text("debug symbols: not packaged\n")
    dist = tmp / "dist"

    def package(*args):
        preexec = (lambda: os.umask(umask)) if umask is not None else None
        p = subprocess.run(["bash", str(PACKAGE), *map(str, args)], cwd=REPO, text=True,
                           capture_output=True, preexec_fn=preexec)
        assert p.returncode == 0, p.stdout + p.stderr

    for target in targets:
        package("binaries", VERSION, target, windows if "windows" in target else unix, dist)
    package("remote-bundle", VERSION, dist)
    package("checksums", dist)
    return dist


@pytest.mark.parametrize("umask", [0o022, 0o077, 0o027])
def test_archive_modes_do_not_depend_on_the_builders_umask(tmp_path, umask):
    dist = make_release(tmp_path, targets=(UNIX_TARGETS[0], WINDOWS_TARGET), umask=umask)
    name = f"nats-hub-{VERSION}-{UNIX_TARGETS[0]}"
    with tarfile.open(dist / f"{name}.tar.gz") as archive:
        modes = {m.name: (m.isdir(), m.mode & 0o777) for m in archive.getmembers()}
    assert modes[name] == (True, 0o755)
    assert modes[f"{name}/LICENSES"] == (True, 0o755)
    for binary in BINARIES:
        assert modes[f"{name}/{binary}"] == (False, 0o755), binary
    for plain in ("README.md", "LICENSE", "NOTICE", "LICENSING.md", "LICENSES/Apache-2.0.txt"):
        assert modes[f"{name}/{plain}"] == (False, 0o644), plain
    assert f"{name}/hub-server.d" not in modes
    with tarfile.open(dist / f"nats-hub-remote-{VERSION}.tar.gz") as archive:
        bundle = {m.name.split("/", 1)[-1]: m.mode & 0o777 for m in archive.getmembers()
                  if m.isfile()}
    assert bundle["install.sh"] == 0o755 and bundle["worker_runtime.py"] == 0o644
    assert set(bundle.values()) == {0o644, 0o755}


def test_windows_archive_is_a_zip_of_the_exe_files_and_is_checksummed(tmp_path):
    dist = make_release(tmp_path)
    name = f"nats-hub-{VERSION}-{WINDOWS_TARGET}"
    with zipfile.ZipFile(dist / f"{name}.zip") as archive:
        entries = {i.filename: i.external_attr >> 16 & 0o777 for i in archive.infolist()}
        assert archive.read(f"{name}/acs.exe") == b"MZ fake acs"
    for binary in BINARIES:
        assert entries[f"{name}/{binary}.exe"] == 0o755
    assert entries[f"{name}/LICENSE"] == 0o644 and f"{name}/LICENSES/Apache-2.0.txt" in entries
    assert not any(n.endswith(".pdb") for n in entries)
    assert list(entries) == sorted(entries)  # a stable entry order
    sums = dict(reversed(line.split("  ")) for line in
                (dist / "SHA256SUMS").read_text().splitlines())
    assert len(sums) == 5  # three tarballs, the zip, the remote bundle
    for asset, digest in sums.items():
        assert hashlib.sha256((dist / asset).read_bytes()).hexdigest() == digest, asset


def test_npm_packages_are_staged_from_checked_archives(tmp_path):
    dist = make_release(tmp_path, umask=0o077)
    out = tmp_path / "npm"
    p = run(["python3", NPM_BUILD, "--version", VERSION, "--dist", dist, "--out", out])
    assert p.returncode == 0, p.stderr
    manifest = json.loads((out / "manifest.json").read_text())
    assert manifest["version"] == "9.9.9" and manifest["publishable"] and not manifest["missing"]
    targets = json.loads((REPO / "packaging/npm/acs/lib/targets.json").read_text())
    assert {t["rust"] for t in targets} == set(UNIX_TARGETS) | {WINDOWS_TARGET}

    main = json.loads((out / "acs/package.json").read_text())
    assert main["name"] == "@agentmemorylabs/acs" and main["version"] == "9.9.9"
    assert main["license"] == "Apache-2.0" and main["bin"] == {"acs": "bin/acs.js"}
    # Every platform, pinned to exactly this version; no install scripts.
    assert main["optionalDependencies"] == {t["package"]: "9.9.9" for t in targets}
    assert "scripts" not in main and "dependencies" not in main
    assert (out / "acs/bin/acs.js").stat().st_mode & 0o777 == 0o755

    sums = dict(reversed(line.split("  ")) for line in
                (dist / "SHA256SUMS").read_text().splitlines())
    for target, entry in zip(targets, manifest["platforms"]):
        pkg_dir = out / entry["dir"]
        pkg = json.loads((pkg_dir / "package.json").read_text())
        assert pkg["name"] == target["package"] == entry["package"]
        assert (pkg["os"], pkg["cpu"]) == ([target["os"]], [target["cpu"]])
        assert pkg.get("libc") == ([target["libc"]] if "libc" in target else None)
        assert pkg["version"] == "9.9.9" and pkg["license"] == "Apache-2.0"
        assert "scripts" not in pkg and "bin" not in pkg
        binary = pkg_dir / "bin" / ("acs.exe" if target["os"] == "win32" else "acs")
        # The binary, 0755 whatever the umask, and nothing from the server side.
        assert binary.stat().st_mode & 0o777 == 0o755
        assert sorted(f.name for f in (pkg_dir / "bin").iterdir()) == [binary.name]
        assert entry["archive_sha256"] == sums[entry["archive"]]
        assert entry["files"][0]["sha256"] == hashlib.sha256(binary.read_bytes()).hexdigest()
        assert "Apache License" in (pkg_dir / "LICENSE").read_text()


def test_npm_build_refuses_what_it_must_not_package(tmp_path):
    dist = make_release(tmp_path, targets=(UNIX_TARGETS[0],))
    out = tmp_path / "npm"

    def build(*extra, version=VERSION):
        return run(["python3", NPM_BUILD, "--version", version, "--dist", dist, "--out", out,
                    *extra])

    missing = build()
    assert missing.returncode == 1 and "no release archive for" in missing.stderr
    partial = build("--allow-missing")
    assert partial.returncode == 0 and "NOT publishable" in partial.stdout
    assert not json.loads((out / "manifest.json").read_text())["publishable"]
    for server in ("hub-server", "hub-admin"):  # BUSL-1.1, in an Apache-2.0 package
        refused = build("--allow-missing", "--bins", f"acs,{server}")
        assert refused.returncode == 1 and "BUSL-1.1" in refused.stderr
    assert build("--allow-missing", "--bins", "hub-delegate").returncode == 1  # no acs
    assert build("--allow-missing", "--bins", "acs,../evil").returncode == 1
    assert build("--allow-missing", "--bins", "acs,hub-nope").returncode == 1  # not in the archive
    assert build("--allow-missing", version="latest").returncode == 1
    more = build("--allow-missing", "--bins", "acs,hub-delegate")
    assert more.returncode == 0, more.stderr
    assert json.loads((out / "acs/package.json").read_text())["bin"] == {
        "acs": "bin/acs.js", "hub-delegate": "bin/hub-delegate.js"}
    # An archive that no longer matches SHA256SUMS is never packaged.
    archive = dist / f"nats-hub-{VERSION}-{UNIX_TARGETS[0]}.tar.gz"
    archive.write_bytes(archive.read_bytes() + b"tampered")
    tampered = build("--allow-missing")
    assert tampered.returncode == 1 and "does not match SHA256SUMS" in tampered.stderr
    (dist / "SHA256SUMS").unlink()
    assert build("--allow-missing").returncode == 1


@pytest.mark.skipif(shutil.which("npm") is None, reason="needs npm")
def test_npm_dry_run_pack_and_offline_install(tmp_path):
    dist = make_release(tmp_path, umask=0o077)
    work = tmp_path / "work"
    p = run(["bash", NPM_SMOKE, VERSION, dist, work])
    assert p.returncode == 0, p.stdout + p.stderr
    # Installed from the tarballs alone, and run through the npm bin.
    assert "`acs --version` → acs 9.9.9" in p.stdout
    packed = work / "packed"
    tarballs = sorted(f.name for f in packed.glob("*.tgz"))
    assert tarballs == [
        "agentmemorylabs-acs-9.9.9.tgz", "agentmemorylabs-acs-darwin-arm64-9.9.9.tgz",
        "agentmemorylabs-acs-linux-arm64-9.9.9.tgz", "agentmemorylabs-acs-linux-x64-9.9.9.tgz",
        "agentmemorylabs-acs-win32-x64-9.9.9.tgz"]
    launcher = json.loads((packed / "acs.dry-run.json").read_text())[0]
    assert launcher["name"] == "@agentmemorylabs/acs" and launcher["version"] == "9.9.9"
    assert {f["path"] for f in launcher["files"]} == {
        "LICENSE", "NOTICE", "README.md", "bin/acs.js", "lib/launch.js", "lib/platform.js",
        "lib/targets.json", "package.json"}
    assert launcher["unpackedSize"] < 64_000  # a launcher, not a binary
    linux = json.loads((packed / "acs-linux-x64.dry-run.json").read_text())[0]
    modes = {f["path"]: f["mode"] & 0o777 for f in linux["files"]}
    assert modes == {"LICENSE": 0o644, "NOTICE": 0o644, "README.md": 0o644,
                     "bin/acs": 0o755, "package.json": 0o644}
    windows = json.loads((packed / "acs-win32-x64.dry-run.json").read_text())[0]
    assert "bin/acs.exe" in {f["path"] for f in windows["files"]}
    # What the tarball holds is what the dry run announced.
    with tarfile.open(packed / "agentmemorylabs-acs-linux-x64-9.9.9.tgz") as archive:
        assert sorted(m.name for m in archive.getmembers()) == sorted(
            f"package/{path}" for path in modes)
    # npm installed the launcher and exactly one platform package: this one's.
    installed = sorted(d.name for d in (work / "install/node_modules/@agentmemorylabs").iterdir())
    assert len(installed) == 2 and installed[0] == "acs" and installed[1].startswith("acs-")


formula_mod = _load(RENDER, "render_formula")


def _fake_sums(tag=VERSION, drop=None):
    names = [f"nats-hub-{tag}-{t}.tar.gz" for t in UNIX_TARGETS if t != drop]
    names += [f"nats-hub-{tag}-{WINDOWS_TARGET}.zip", f"nats-hub-remote-{tag}.tar.gz"]
    return {name: hashlib.sha256(name.encode()).hexdigest() for name in names}


def _pairs(text):
    """`[(url, sha256)]` in the order the formula states them."""
    return re.findall(r'url "([^"]+)"\s+sha256 "([0-9a-f]{64})"', text)


def test_formula_takes_its_checksums_from_sha256sums(tmp_path):
    sums = _fake_sums()
    text = formula_mod.render(VERSION, sums)
    assert 'version "9.9.9"' in text and 'license "Apache-2.0"' in text
    pairs = _pairs(text)
    assert len(pairs) == 3
    base = f"https://github.com/jarmen423/agent-communication-server/releases/download/{VERSION}"
    for url, digest in pairs:
        assert url.startswith(base + "/") and sums[url.rsplit("/", 1)[1]] == digest
    # The server side is BUSL-1.1 and stays out of an Apache-2.0 formula.
    assert 'Dir["hub-*"] - %w[hub-server hub-admin]' in text
    assert ".zip" not in text  # Homebrew has no Windows
    local = formula_mod.render(VERSION, sums, "file:///tmp/dist/")
    assert all(url.startswith("file:///tmp/dist/nats-hub-") for url, _ in _pairs(local))

    for target in UNIX_TARGETS:  # every platform, or nothing
        with pytest.raises(formula_mod.RenderError, match=target):
            formula_mod.render(VERSION, _fake_sums(drop=target))
    for bad in ("9.9.9", "latest", "v9.9", 'v1.0.0"; system "id'):
        with pytest.raises(formula_mod.RenderError):
            formula_mod.render(bad, sums)
    with pytest.raises(formula_mod.RenderError):
        formula_mod.render(VERSION, sums, "http://plain.example")

    # The CLI, from a real SHA256SUMS written by package.sh.
    dist = make_release(tmp_path)
    out = tmp_path / "acs.rb"
    p = run(["python3", RENDER, "--version", VERSION, "--sha256sums", dist / "SHA256SUMS",
             "--output", out])
    assert p.returncode == 0, p.stderr
    written = dict(reversed(line.split("  ")) for line in
                   (dist / "SHA256SUMS").read_text().splitlines())
    for url, digest in _pairs(out.read_text()):
        archive = dist / url.rsplit("/", 1)[1]
        assert written[archive.name] == digest == hashlib.sha256(archive.read_bytes()).hexdigest()
    if shutil.which("ruby"):
        assert run(["ruby", "-c", out]).returncode == 0


def test_committed_formula_is_the_renderers_output_for_a_real_release():
    text = FORMULA.read_text()
    tag = re.search(r"# release (v\S+)\.", text).group(1)
    pairs = _pairs(text)
    assert [url.rsplit("/", 1)[1] for url, _ in pairs] == [
        f"nats-hub-{tag}-{t}.tar.gz" for t in
        ("aarch64-apple-darwin", "aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu")]
    sums = {url.rsplit("/", 1)[1]: digest for url, digest in pairs}
    # Byte for byte what the renderer writes: nobody edited it by hand.
    assert formula_mod.render(tag, sums) == text
    assert f"/releases/download/{tag}/" in text
    if shutil.which("ruby"):
        assert run(["ruby", "-c", FORMULA]).returncode == 0


def test_release_workflow_builds_every_packaged_platform():
    workflow = (REPO / ".github/workflows/release.yml").read_text()
    targets = json.loads((REPO / "packaging/npm/acs/lib/targets.json").read_text())
    for target in targets:
        assert f"target: {target['rust']}" in workflow, target["rust"]
    for target in formula_mod.PLATFORMS:
        assert f"target: {target}" in workflow, target
    for step in ("packaging/npm/smoke.sh", "packaging/homebrew/render_formula.py",
                 "packaging/release/brew_smoke.sh"):
        assert step in workflow, step
