#!/usr/bin/env python3
"""Check every command the site shows against the real argument parsers.

    python3 docs/homepage-audit-2026-12-15/check_commands.py \\
        docs/homepage-audit-2026-12-15/report.json target/debug

`report.json` (written by audit.mjs) lists every line in a code block that
starts with `acs` or `hub-…`. Each one is parsed by the binary itself: the
command is run with `--help` appended, so clap accepts or rejects every
subcommand, flag and enumerated value before it and nothing is executed.
What follows a `--` separator is checked as a command of its own (`acs exec
<id> -- hub-delegate …`) or against the worker's own flags (`acs worker run
claude … -- --repo …`).

Documentation shorthand is expanded first: `a|b|c` and `x | y` are
alternatives, `[--flag v]` is optional (checked as present), `…`/`...` and
`# comments` are dropped, and ` · ` separates two commands. Three kinds of
shorthand are accepted and marked as such in the output:

- a flag named without its value (`hub-worker --execute`): the parser knows
  the flag and only misses the value;
- a placeholder where a fixed set or a number is expected (`<backend>`, `N`):
  the parser knows the argument and only rejects the stand-in;
- a subcommand's flag written after the bare program (`hub-admin --role`):
  some subcommand of that program accepts it.

Prints one line per command and writes <report dir>/commands.json. Exits 1
if any command is refused.
"""

from __future__ import annotations

import itertools
import json
import re
import shlex
import subprocess
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
# Python workers `acs worker run <backend> -- …` hands its extra arguments to.
WORKER_SCRIPT = "{backend}_worker.py"
PROSE = re.compile(r"^hub-server wave orchestrator$")  # a phrase in a table, not a command


def split_commands(line: str) -> list[str]:
    """One documentation line → the commands on it."""
    line = re.sub(r"\s+#\s.*$", "", line)  # trailing comment
    parts = re.split(r"\s+·\s+|\s{3,}(?=(?:acs|hub-[a-z]+)\s)", line)
    return [p.strip() for p in parts if re.match(r"^(acs|hub-[a-z]+)(\s|$)", p.strip())]


def variants(command: str) -> list[str]:
    """Expand `a|b|c`, `x | y` alternatives and drop the shorthand marks."""
    command = command.replace("…", "").replace("...", "")
    command = re.sub(r"[\[\]]", " ", command)  # optional parts: check them as given
    # `list --scope repo | --all --json`: alternatives for the rest of the line.
    if " | " in command:
        head, *alternatives = command.split(" | ")
        tokens = head.split()
        # The first alternative starts at the last flag of the head.
        cut = max((i for i, t in enumerate(tokens) if t.startswith("--")), default=len(tokens))
        prefix = " ".join(tokens[:cut])
        return [v for alt in [" ".join(tokens[cut:]), *alternatives]
                for v in variants(f"{prefix} {alt}")]
    tokens = command.split()
    choices = [t.split("|") if re.fullmatch(r"[A-Za-z0-9_-]+(\|[A-Za-z0-9_-]+)+", t) else [t]
               for t in tokens]
    return [" ".join(combo) for combo in itertools.product(*choices)]


PLACEHOLDER = re.compile(r"^(<[^>]*>|[A-Z][A-Z_]*)$")


def run_help(binary: Path, args: list[str]) -> tuple[bool, str]:
    proc = subprocess.run([str(binary), *args, "--help"], capture_output=True, text=True,
                          timeout=30)
    detail = (proc.stderr.strip().splitlines() or [""])[0]
    return proc.returncode == 0, detail


def subcommands(binary: Path) -> list[str]:
    out = subprocess.run([str(binary), "--help"], capture_output=True, text=True, timeout=30).stdout
    section = out.split("Commands:", 1)[1].split("\n\n", 1)[0] if "Commands:" in out else ""
    return [line.split()[0] for line in section.splitlines() if line.strip()
            and line.split()[0] != "help"]


def parse(binary: Path, args: list[str]) -> tuple[bool, str]:
    """Does the binary's own parser accept `args`? Shorthand counts, and says so."""
    ok, detail = run_help(binary, args)
    if ok:
        return True, ""
    # `--flag` at the end of a mention: known flag, value left out.
    if re.search(r"a value is required for '(--[a-z-]+)", detail) and args and \
            args[-1].startswith("--"):
        return True, f"shorthand: {args[-1]} named without its value"
    # A stand-in where the parser wants one of a fixed set, or a number.
    rejected = re.search(r"invalid value '([^']*)' for", detail)
    if rejected and PLACEHOLDER.match(rejected.group(1)):
        return True, f"shorthand: placeholder {rejected.group(1)}"
    # A subcommand's flag written right after the program name.
    if "unexpected argument" in detail and args and args[0].startswith("--"):
        for sub in subcommands(binary):
            if parse(binary, [sub, *args])[0]:
                return True, f"shorthand: a flag of `{binary.name} {sub}`"
    return False, detail


def check(command: str, bins: Path) -> tuple[bool, str]:
    try:
        tokens = shlex.split(command)
    except ValueError as e:
        return False, f"unparsable: {e}"
    name, args = tokens[0], tokens[1:]
    binary = bins / name
    if not binary.is_file():
        return False, f"no such binary: {name}"
    head, tail = (args[:args.index("--")], args[args.index("--") + 1:]) if "--" in args \
        else (args, [])
    ok, detail = parse(binary, head)
    if not ok:
        return False, detail
    if not tail:
        return True, detail
    if re.match(r"^(acs|hub-[a-z]+)$", tail[0]):  # acs exec <id> -- hub-…
        return check(shlex.join(tail), bins)
    if name == "acs" and head[:2] == ["worker", "run"] and len(head) > 2:
        backend = head[2]
        if backend == "hub-worker":
            return check(shlex.join(["hub-worker", *tail]), bins)
        script = REPO / WORKER_SCRIPT.format(backend=backend)
        if script.is_file() and not backend.startswith("<"):
            python = REPO / ".venv/bin/python"
            proc = subprocess.run([str(python if python.is_file() else "python3"), str(script),
                                   *tail, "--help"], capture_output=True, text=True, timeout=60,
                                  cwd=REPO)
            return proc.returncode == 0, (proc.stderr.strip().splitlines() or [""])[-1] \
                if proc.returncode else f"worker flags accepted by {script.name}"
    return True, "arguments after -- are passed through"


def main() -> int:
    report_path, bins = Path(sys.argv[1]), Path(sys.argv[2])
    lines = json.loads(report_path.read_text())["commands"]
    results, failed = [], 0
    for line in lines:
        if PROSE.match(line):
            results.append({"line": line, "skipped": "prose, not a command"})
            continue
        for command in split_commands(line):
            for variant in variants(command):
                ok, detail = check(variant, bins)
                results.append({"line": line, "command": variant, "ok": ok, "detail": detail})
                failed += not ok
                print(("ok   " if ok else "FAIL ") + variant + (f"   [{detail}]" if detail else ""))
    checked = [r for r in results if "command" in r]
    summary = {"lines": len(lines), "commands": len(checked), "refused": failed,
               "shorthand": sum(r["detail"].startswith("shorthand") for r in checked),
               "acs_commands": sum(r["command"].startswith("acs ") for r in checked),
               "acs_refused": sum(r["command"].startswith("acs ") and not r["ok"]
                                  for r in checked),
               "binaries": sorted({r["command"].split()[0] for r in checked})}
    (report_path.parent / "commands.json").write_text(
        json.dumps({"summary": summary, "results": results}, indent=2) + "\n")
    print(json.dumps(summary))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
