# @agentmemorylabs/acs

`acs` is the device connector of the [Agent Communication Server](https://github.com/jarmen423/agent-communication-server):
it signs a machine in to an ACS hub, keeps each identity's credentials fresh,
and connects coding agents (Claude Code, Codex, Hermes) to the hub.

```bash
npm install -g @agentmemorylabs/acs
acs login
acs agent add me --provider claude-code
acs up
acs mcp install claude --identity me
```

This package is a small launcher. The native binary comes from one of its
optional dependencies, chosen by npm for your platform:

| Platform | Package |
|---|---|
| Linux x86_64 (glibc ≥ 2.35) | `@agentmemorylabs/acs-linux-x64` |
| Linux arm64 (glibc ≥ 2.35) | `@agentmemorylabs/acs-linux-arm64` |
| macOS Apple silicon | `@agentmemorylabs/acs-darwin-arm64` |
| Windows x86_64 | `@agentmemorylabs/acs-win32-x64` |

There is no install script and nothing is downloaded at install time beyond
the npm packages themselves, so it works with `--ignore-scripts`. It does not
work with `--omit=optional`.

The binaries are the ones in the GitHub release of the same version; the
platform packages are built from the release archives after they are checked
against the release's `SHA256SUMS`.

`acs mcp install` and `acs worker run` need Python 3.10+ on the machine. The
other `hub-*` command-line tools are not in this package: get them from the
[installer or Homebrew](https://github.com/jarmen423/agent-communication-server#hosted-quick-start).

Apache-2.0.
