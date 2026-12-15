#!/usr/bin/env bash
# brew_smoke.sh — install a rendered formula with Homebrew and run its test.
#
#   packaging/release/brew_smoke.sh <acs.rb>
#
# Homebrew only installs formulae from a tap, so the formula is copied into a
# throwaway local tap (acs-smoke/local), installed from there, tested with
# `brew test`, and removed again. Render the formula with
# `--base-url file://…/dist` to test archives that are not published yet.
# Used by .github/workflows/release.yml; needs `brew` (on GitHub's Linux
# runners it is in /home/linuxbrew/.linuxbrew/bin).
set -euo pipefail

[[ $# -eq 1 && -f "$1" ]] || { echo "usage: brew_smoke.sh <acs.rb>" >&2; exit 2; }
formula="$1"
brew="$(command -v brew || true)"
[[ -n "$brew" ]] || brew=/home/linuxbrew/.linuxbrew/bin/brew
[[ -x "$brew" ]] || { echo "brew_smoke.sh: brew not found" >&2; exit 1; }

export HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_ANALYTICS=1 HOMEBREW_NO_INSTALL_CLEANUP=1
export HOMEBREW_NO_ENV_HINTS=1 HOMEBREW_NO_INSTALL_FROM_API=1

tap=acs-smoke/local
cleanup() {
  "$brew" uninstall --force acs >/dev/null 2>&1 || true
  "$brew" untap "$tap" >/dev/null 2>&1 || true
}
trap cleanup EXIT
cleanup

"$brew" tap-new --no-git "$tap" >/dev/null
tap_dir="$("$brew" --repository "$tap")"
mkdir -p "$tap_dir/Formula"
cp "$formula" "$tap_dir/Formula/acs.rb"

"$brew" install "$tap/acs"
"$brew" test "$tap/acs"
prefix="$("$brew" --prefix)"
"$prefix/bin/acs" --version
"$prefix/bin/hub-delegate" --help >/dev/null
[[ ! -e "$prefix/bin/hub-server" ]] || { echo "brew_smoke.sh: hub-server was installed" >&2; exit 1; }
echo "brew smoke: $("$prefix/bin/acs" --version) installed from $formula"
