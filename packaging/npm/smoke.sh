#!/usr/bin/env bash
# smoke.sh — dry-run the npm packaging of one release, end to end.
#
#   packaging/npm/smoke.sh <version> <dist-dir> <work-dir> [build.py options]
#
# 1. build.py stages the launcher and the platform packages from the release
#    archives in <dist-dir> (each checked against its SHA256SUMS);
# 2. `npm pack --dry-run --json` records what every package would publish
#    (<work-dir>/packed/<package>.dry-run.json);
# 3. `npm pack` writes the real tarballs (<work-dir>/packed/*.tgz);
# 4. the launcher and this machine's platform package are installed from
#    those tarballs with the network off, and `acs --version` is run through
#    the npm bin.
#
# Nothing is published. Used by .github/workflows/release.yml and by
# tests/python/test_packaging_npm.py. Extra arguments go to build.py
# (`--allow-missing` for a release directory that has one platform only).
set -euo pipefail

[[ $# -ge 3 ]] || { echo "usage: smoke.sh <version> <dist-dir> <work-dir> [build.py options]" >&2; exit 2; }
version="$1" dist="$2" work="$3"
shift 3
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
python="$(command -v python3 || command -v python)"
for tool in node npm; do
  command -v "$tool" >/dev/null 2>&1 || { echo "smoke.sh: $tool not found" >&2; exit 1; }
done

mkdir -p "$work"
work="$(cd "$work" && pwd)"
rm -rf "$work/stage" "$work/packed" "$work/install"
"$python" "$here/build.py" --version "$version" --dist "$dist" --out "$work/stage" "$@"

mkdir -p "$work/packed"
for dir in "$work"/stage/*/; do
  name="$(basename "$dir")"
  (cd "$dir" && npm pack --dry-run --json >"$work/packed/$name.dry-run.json" 2>/dev/null)
  (cd "$dir" && npm pack --pack-destination "$work/packed" >/dev/null 2>&1)
done
cp "$work/stage/manifest.json" "$work/packed/manifest.json"

# The platform package npm would pick on this machine.
platform_dir="$(node -e '
  const p = require(process.argv[1]);
  const target = p.targetFor();
  if (!target) { console.error(`no npm package for ${p.platformKey()}`); process.exit(1); }
  console.log(target.package.split("/")[1]);
' "$here/acs/lib/platform.js")"
if [[ ! -d "$work/stage/$platform_dir" ]]; then
  echo "smoke.sh: $platform_dir was not staged (no release archive for this platform)" >&2
  exit 1
fi
tarball() {  # tarball <staged dir name> → the .tgz npm packed from it
  local pkg
  pkg="$(node -p 'const p = require(process.argv[1]); `${p.name.replace("@", "").replace("/", "-")}-${p.version}.tgz`' \
    "$work/stage/$1/package.json")"
  echo "$work/packed/$pkg"
}

mkdir -p "$work/install"
(cd "$work/install" && npm install --prefix . --offline --no-audit --no-fund --loglevel=error \
  "$(tarball "$platform_dir")" "$(tarball acs)" >/dev/null)
shim="$work/install/node_modules/.bin/acs"
[[ -e "$shim" || -e "$shim.cmd" ]] || { echo "smoke.sh: npm did not link the acs bin" >&2; exit 1; }
reported="$("$shim" --version)"
echo "npm smoke: $(node -p 'require(process.argv[1]).version' "$work/stage/acs/package.json") installed from tarballs; \`acs --version\` → $reported"
