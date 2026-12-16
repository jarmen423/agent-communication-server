"""The npm launcher of @agentmemorylabs/acs: it finds this platform's binary
and runs it with the caller's arguments, exit status and signals.

The packages are staged by packaging/npm/build.py from a fake release and
laid out the way npm installs them. Needs `node`; no npm, no network.
"""
import json
import os
import shutil
import signal
import subprocess
import time
from pathlib import Path

import pytest

from test_packaging_dist import NPM_BUILD, REPO, VERSION, make_release, run

PLATFORM_JS = REPO / "packaging/npm/acs/lib/platform.js"
pytestmark = pytest.mark.skipif(
    shutil.which("node") is None or shutil.which("bash") is None, reason="needs node and bash")


def node(expr: str) -> str:
    p = run(["node", "-e", f"const p = require({json.dumps(str(PLATFORM_JS))}); {expr}"])
    assert p.returncode == 0, p.stderr
    return p.stdout.strip()


@pytest.fixture
def installed(tmp_path):
    """`(launcher script, native binary path)` in an npm-style node_modules."""
    host = node("const t = p.targetFor(); console.log(t ? t.package : '')")
    if not host or "win32" in host:
        pytest.skip("no fake binary for this platform")
    dist = make_release(tmp_path)
    stage = tmp_path / "stage"
    built = run(["python3", NPM_BUILD, "--version", VERSION, "--dist", dist, "--out", stage])
    assert built.returncode == 0, built.stderr
    scope = tmp_path / "prefix/node_modules/@agentmemorylabs"
    scope.mkdir(parents=True)
    for name in ("acs", host.split("/")[1]):
        shutil.copytree(stage / name, scope / name)
    return scope / "acs/bin/acs.js", scope / host.split("/")[1] / "bin/acs"


def script(path: Path, body: str) -> None:
    path.write_text("#!/bin/sh\n" + body)
    path.chmod(0o755)


def test_arguments_output_and_exit_status_pass_through(installed):
    launcher, binary = installed
    script(binary, 'printf "%s|" "$@"; echo "in=$(cat)"; echo oops >&2; exit 7\n')
    p = subprocess.run(["node", str(launcher), "exec", "me", "--", "a b", "--flag=x y"],
                       input="piped", capture_output=True, text=True, timeout=30)
    assert p.returncode == 7
    assert p.stdout == "exec|me|--|a b|--flag=x y|in=piped\n" and p.stderr == "oops\n"
    script(binary, "exit 0\n")
    assert subprocess.run(["node", str(launcher)], timeout=30).returncode == 0


def test_a_binary_that_lost_its_execute_bit_still_runs(installed):
    launcher, binary = installed
    script(binary, 'echo "acs 9.9.9"\n')
    binary.chmod(0o644)  # what an installer that drops modes leaves behind
    p = subprocess.run(["node", str(launcher), "--version"], capture_output=True, text=True,
                       timeout=30)
    assert (p.returncode, p.stdout) == (0, "acs 9.9.9\n")


def test_sigterm_reaches_the_binary_and_its_death_by_signal_is_reported(installed):
    launcher, binary = installed
    # A supervisor signals the wrapper only: the binary must not outlive it.
    script(binary, 'trap "echo stopping; exit 3" TERM\necho ready\n'
                   'while :; do sleep 0.05; done\n')
    proc = subprocess.Popen(["node", str(launcher), "up", "--foreground"],
                            stdout=subprocess.PIPE, text=True)
    try:
        assert proc.stdout.readline() == "ready\n"
        proc.send_signal(signal.SIGTERM)
        assert proc.wait(timeout=15) == 3
        assert proc.stdout.read() == "stopping\n"
    finally:
        if proc.poll() is None:
            proc.kill()
    # A binary killed by a signal: the wrapper ends the same way.
    script(binary, "kill -KILL $$\n")
    assert subprocess.run(["node", str(launcher)], timeout=30).returncode == -signal.SIGKILL
    # Ctrl-C goes to the whole foreground group, so the wrapper must not
    # forward it (the binary would see two) and must wait for the binary.
    script(binary, 'trap "echo interrupted; exit 4" INT\necho ready\n'
                   'while :; do sleep 0.05; done\n')
    proc = subprocess.Popen(["node", str(launcher)], stdout=subprocess.PIPE, text=True,
                            start_new_session=True)
    try:
        assert proc.stdout.readline() == "ready\n"
        os.killpg(proc.pid, signal.SIGINT)
        assert proc.wait(timeout=15) == 4
        assert proc.stdout.read() == "interrupted\n"  # once, not twice
    finally:
        if proc.poll() is None:
            os.killpg(proc.pid, signal.SIGKILL)


def test_signal_handling_is_in_place_before_the_binary_starts(installed):
    """A Ctrl-C to the group can come as soon as the binary runs, so the
    launcher must ignore SIGINT and forward the others from before it starts
    the binary. Before, it started the binary first: on a busy CI runner an
    early SIGINT killed node itself (status -2 where the test above wants 4).
    Here spawn is a stub that records the listeners in place when it runs."""
    launcher, _binary = installed
    launch = launcher.parent.parent / "lib" / "launch.js"
    probe = """
const cp = require("node:child_process");
const { EventEmitter } = require("node:events");
cp.spawn = () => {
  const seen = {};
  for (const s of ["SIGINT", "SIGTERM", "SIGHUP", "SIGQUIT"]) seen[s] = process.listenerCount(s);
  console.log(JSON.stringify(seen));
  const child = new EventEmitter();
  child.kill = () => {};
  setImmediate(() => child.emit("exit", 0, null));
  return child;
};
require(%s)("acs");
""" % json.dumps(str(launch))
    p = subprocess.run(["node", "-e", probe], capture_output=True, text=True, timeout=30)
    assert p.returncode == 0, p.stderr
    assert json.loads(p.stdout) == {"SIGINT": 1, "SIGTERM": 1, "SIGHUP": 1, "SIGQUIT": 1}


def test_missing_platform_package_is_explained(installed):
    launcher, binary = installed
    shutil.rmtree(binary.parent.parent)  # as after `npm install --omit=optional`
    t0 = time.monotonic()
    p = subprocess.run(["node", str(launcher), "login"], capture_output=True, text=True,
                       timeout=30)
    assert p.returncode == 1 and time.monotonic() - t0 < 10
    assert "is not installed" in p.stderr and "--omit=optional" in p.stderr
    assert p.stderr.startswith("acs (npm): ") and p.stderr.count("\n") == 1  # no stack trace


def test_platform_table():
    assert node("console.log(p.platformKey('linux', 'x64', false))") == "linux-x64"
    assert node("console.log(p.platformKey('linux', 'arm64', true))") == "linux-arm64-musl"
    assert node("console.log(p.platformKey('darwin', 'arm64'))") == "darwin-arm64"
    assert node("console.log(p.platformKey('win32', 'x64'))") == "win32-x64"
    packages = json.loads(node("console.log(JSON.stringify(p.TARGETS.map(t => [t.node, t.package])))"))
    assert dict(packages) == {
        "linux-x64": "@agentmemorylabs/acs-linux-x64",
        "linux-arm64": "@agentmemorylabs/acs-linux-arm64",
        "darwin-arm64": "@agentmemorylabs/acs-darwin-arm64",
        "win32-x64": "@agentmemorylabs/acs-win32-x64"}
    # The binary sits in the platform package's bin/, with .exe on Windows.
    resolve = "{resolve: (id) => '/nm/' + id}"
    assert node(f"console.log(p.binaryPath('acs', {{key: 'linux-x64', ...{resolve}}}))") == \
        "/nm/@agentmemorylabs/acs-linux-x64/bin/acs"
    assert node(f"console.log(p.binaryPath('acs', {{key: 'win32-x64', ...{resolve}}}))").endswith(
        "acs-win32-x64/bin/acs.exe")
    # No build for these: say so, and say what there is.
    for key in ("linux-x64-musl", "darwin-x64", "freebsd-x64", "win32-arm64"):
        message = node(f"try {{ p.binaryPath('acs', {{key: '{key}'}}); }} "
                       "catch (e) { console.log(e.message); }")
        assert f"no prebuilt binary for {key}" in message and "linux-x64" in message
