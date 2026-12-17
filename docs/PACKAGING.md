# Packaging: npm, Homebrew and Windows

`acs` and the client CLIs reach users through the release archives and the
`curl … | sh` installer ([`RELEASING.md`](RELEASING.md)). This page covers
the other channels. They are built from the same archives, and they are
**dry runs today**: every release pipeline run stages, packs and installs
them, and nothing is published to the npm registry or to a tap until
somebody does the publishing step below.

| Channel | What it installs | Platforms | State |
|---|---|---|---|
| Release archive + `install_remote.sh` | `acs`, every `hub-*` CLI | Linux x86_64/arm64, macOS arm64 | published |
| Release `.zip` | `acs.exe` and the client `hub-*.exe` | Windows x86_64 | built by the pipeline from the next tag on |
| npm `@agentmemorylabs/acs` | `acs` | Linux x86_64/arm64 (glibc), macOS arm64, Windows x86_64 | dry run |
| Homebrew `acs` | `acs` and the client `hub-*` CLIs | macOS arm64, Linux x86_64/arm64 | formula in `Formula/acs.rb` for v0.0.3; not announced |

`hub-server` and `hub-admin` are BUSL-1.1. They are in the Unix release
archives and nowhere else: the npm packages and the formula are Apache-2.0
and leave them out, and the Windows build doesn't compile them.

## Windows

`acs` and the client crate build and run on Windows
(`x86_64-pc-windows-msvc` in the release pipeline). What differs from Unix:

| | Unix | Windows |
|---|---|---|
| Device state | `$ACS_HOME`, else `~/.config/acs`; the directory is made `0700` | `%ACS_HOME%`, else `%USERPROFILE%\.config\acs`; the directory gets a protected DACL for you, SYSTEM and Administrators, which everything inside inherits. `acs` refuses a directory it can't restrict (FAT, exFAT) |
| Refresh token | Keychain / Secret Service, else a `0600` file | Credential Manager, else a file in the profile |
| `acs env <id>` | `export …` lines for `eval "$(acs env <id>)"` | `$env:…` lines: `acs env <id> \| Out-String \| Invoke-Expression`. `--shell posix\|powershell` picks one explicitly. The PowerShell lines are pure ASCII: a character outside printable ASCII, including the typographic quotes U+2018–U+201B that PowerShell also ends a string at, is written `[char]0xNNNN` (`'C:\Users\O' + [char]0x2019 + 'Brien\…'`), so no value can end its string and no console code page can garble it |
| `acs up` | installs a systemd or launchd user service | not available: run `acs up --foreground` (from Task Scheduler, say) |
| `acs down` | SIGTERM | writes `daemon.stop` in the device directory; the daemon sees it within a second |
| Python for `mcp install` / `worker run` | `python3`, venv in `…/.venv/bin/python` | `python`, venv in `…\.venv\Scripts\python.exe` |
| `hub-worker --execute` on a timeout, a cancel or shutdown | SIGKILL to the command's process group | terminates the command's Job Object, so what the command started dies too |

`hub-server` is not built for Windows. The Python workers that
`acs worker run` starts are not tested there: their process handling
(`worker_backends/proc.py`) is written for POSIX process groups.

Checks:

```bash
make check-windows    # clippy for x86_64-pc-windows-gnu, from Linux (needs mingw-w64)
```

CI builds, lints and tests `acs` and `nats-hub-client` natively on
`windows-latest` and `macos-latest` on every push (`client-platforms` in
`ci.yml`).

## npm

```
@agentmemorylabs/acs               the launcher: bin/acs.js, lib/, no install script
├─ @agentmemorylabs/acs-linux-x64      optionalDependencies, each with "os"/"cpu"
├─ @agentmemorylabs/acs-linux-arm64    (and "libc": ["glibc"] on Linux), holding
├─ @agentmemorylabs/acs-darwin-arm64   bin/acs for that platform
└─ @agentmemorylabs/acs-win32-x64
```

npm installs the one platform package that matches the machine. The
launcher finds it, runs the binary with the caller's arguments and standard
streams, and returns its exit status. SIGTERM, SIGHUP and SIGQUIT sent to
the launcher are passed on; Ctrl-C is not, because the terminal already
sends it to the binary. There is no `postinstall` and nothing is downloaded
outside npm, so `--ignore-scripts` works. `--omit=optional` does not, and
the launcher says so.

Only `acs` is shipped (8 MB unpacked per platform). Each client `hub-*` CLI
would add 5 to 8 MB per platform; `packaging/npm/build.py --bins
acs,hub-delegate,…` adds some. The server binaries are refused.

**How the packages are made.** `packaging/npm/build.py` takes the release
archives, refuses any that doesn't match the `SHA256SUMS` next to it, and
copies `acs` out of each into a package directory. The platform table is
`packaging/npm/acs/lib/targets.json`, read by both the build script and the
launcher. File modes are set explicitly, so they don't depend on the
builder's umask.

```bash
packaging/npm/smoke.sh v0.0.3 dist work        # stage, pack, install offline, run acs
packaging/npm/smoke.sh v0.0.3 dist work --allow-missing   # with one platform's archive only
```

`smoke.sh` writes `work/packed/*.tgz`, one `*.dry-run.json` per package
(what `npm pack --dry-run` would publish) and `manifest.json` (which archive
each binary came from, with SHA-256 sums). The release workflow runs it in
`assemble` and keeps the result as the `npm-packages` artifact; the
`install-smoke` job then installs the tarballs on macOS and Windows and runs
`acs --version` through npm's bin shim.

**Publishing** is not automated. From a release run's `npm-packages`
artifact, as an owner of the `@agentmemorylabs` scope:

```bash
for t in agentmemorylabs-acs-*-*.tgz; do npm publish --access public "$t"; done   # platforms first
npm publish --access public agentmemorylabs-acs-<version>.tgz                     # then the launcher
```

Publish the platform packages first: the launcher pins them to its exact
version.

## Homebrew

`Formula/acs.rb` makes this repository a tap:

```bash
brew tap agentmemorylabs/acs https://github.com/jarmen423/agent-communication-server
brew install agentmemorylabs/acs/acs
```

The formula downloads the release archive for the platform, checks its
`sha256`, and installs `acs` and the client `hub-*` CLIs. There is no Intel
macOS build, and the formula says so (`depends_on arch: :arm64`).

`acs up` installs a user service that points at the installed binary. On
Linux that is a versioned Cellar path, so run `acs up` again after
`brew upgrade acs` (the formula's caveats say this).

**Checksum pipeline.** The formula is never written by hand.
`packaging/homebrew/render_formula.py` renders it from a release's
`SHA256SUMS`, the same file the installers verify downloads against, and
refuses to render unless every platform is in it:

```bash
packaging/homebrew/render_formula.py --version v0.0.4 \
    --sha256sums dist/SHA256SUMS --output Formula/acs.rb
```

The release workflow renders `acs.rb` in `assemble` and attaches it to the
GitHub release. It also renders a copy that points at the freshly built
archives and installs and tests it with Homebrew (`brew_smoke.sh`) on Linux
and on macOS. After a release, copy the release's `acs.rb` to
`Formula/acs.rb` and commit it; that is the step that moves the tap.
`tests/python/test_packaging_dist.py` fails if `Formula/acs.rb` is not
exactly what the renderer writes.

## Tests

- `tests/python/test_packaging_dist.py`: archive modes under three umasks,
  the Windows zip, the staged npm packages (fields, pins, modes, what is
  refused), `npm pack --dry-run` and an offline install from the tarballs,
  the formula renderer and the committed formula, and that the release
  workflow builds every platform the npm table and the formula name.
- `tests/python/test_packaging_launcher.py`: the launcher's arguments, exit
  status, signals, a missing platform package, the platform table.
- `crates/acs`: `platform::tests`, `local::tests::atomic_writes_…`,
  `tests/cli.rs` (`env --shell`, the daemon's stop file). They run on
  Windows and macOS in CI.
