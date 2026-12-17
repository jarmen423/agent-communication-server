#!/usr/bin/env bash
# package.sh — build the nats-hub release assets from already-built binaries.
#
# Used by .github/workflows/release.yml and runnable locally. It never builds
# Rust and never publishes anything; it only lays out tarballs and checksums.
#
#   package.sh binaries <version> <target> <bin-dir> <out-dir>
#       Tar `acs` and every `hub-*` executable in <bin-dir> (a cargo `release/` dir)
#       plus README.md and the license files (LICENSE, NOTICE, LICENSING.md,
#       LICENSES/) into
#       <out-dir>/nats-hub-<version>-<target>.tar.gz
#       A Windows <target> (`*-windows-*`) takes the `.exe` files and writes
#       <out-dir>/nats-hub-<version>-<target>.zip instead.
#
#   package.sh remote-bundle <version> <out-dir>
#       Tar the Python remote-worker bundle (packaging/remote/FILES.txt +
#       install.sh) into <out-dir>/nats-hub-remote-<version>.tar.gz
#
#   package.sh checksums <dir>
#       Write <dir>/SHA256SUMS over every *.tar.gz and *.zip in <dir>, then
#       verify it.
#
# File modes in an archive never depend on the umask of the machine that
# built it: directories and executables are 0755, everything else 0644.
#
# Asset naming is a contract with scripts/install_remote.sh and
# packaging/remote/install.sh: they read SHA256SUMS and pick the line ending
# in `-<target>.tar.gz` (binaries) or starting `nats-hub-remote-` (bundle).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

die() { echo "package.sh: $*" >&2; exit 1; }

STAGES=()
STAGE=""
cleanup() { local d; for d in "${STAGES[@]+"${STAGES[@]}"}"; do rm -rf "$d"; done; }
trap cleanup EXIT
# new_stage: make a temp dir, register it for cleanup, return it in $STAGE.
# (Not via $(...): a subshell would lose the STAGES registration.)
new_stage() { STAGE="$(mktemp -d)"; STAGES+=("$STAGE"); }

sha256_of() {  # sha256_of <file> → hex digest
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    die "need sha256sum or shasum"
  fi
}

# An archive is shared: whoever unpacks it (root included, and root's tar
# keeps the stored modes) gets these permissions. `cp` and `mkdir` staged the
# files through this process's umask, so under umask 077 they are 0700/0600.
# Set them outright. `X` adds execute only to directories and to files that
# already had an execute bit.
normalize_modes() {  # normalize_modes <dir>
  chmod -R u=rwX,go=rX "$1"
}

# Deterministic-ish tarball: sorted entries, fixed owner. (GNU tar and bsdtar
# differ in flags, so only use the portable subset.)
make_tarball() {  # make_tarball <staging-parent> <dir-name> <out-file>
  local parent="$1" name="$2" out="$3"
  normalize_modes "$parent/$name"
  (cd "$parent" && tar -czf "$out" "$name")
}

# Zip for Windows, through Python's zipfile: `zip` is not on every builder
# (Git Bash has none), Python is. Entries are sorted.
make_zip() {  # make_zip <staging-parent> <dir-name> <out-file>
  local parent="$1" name="$2" out="$3" python
  normalize_modes "$parent/$name"
  python="$(command -v python3 || command -v python || true)"
  [[ -n "$python" ]] || die "need python3 (or python) to write a .zip"
  (cd "$parent" && "$python" - "$name" "$out" <<'PY'
import pathlib
import sys
import zipfile

name, out = sys.argv[1:3]
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
    for path in sorted(pathlib.Path(name).rglob("*")):
        if path.is_file():
            archive.write(path, path.as_posix())
PY
  )
}

# The repo is licensed by path (LICENSING.md), so every asset ships the
# pointer LICENSE, NOTICE, the plain-language LICENSING.md and the full texts
# in LICENSES/.
copy_license_files() {  # copy_license_files <dest-dir>
  local f
  for f in LICENSE NOTICE LICENSING.md; do
    [[ -f "$REPO_ROOT/$f" ]] || die "missing $f"
    cp "$REPO_ROOT/$f" "$1/"
  done
  [[ -d "$REPO_ROOT/LICENSES" ]] || die "missing LICENSES/"
  cp -R "$REPO_ROOT/LICENSES" "$1/LICENSES"
}

cmd_binaries() {
  [[ $# -eq 4 ]] || die "usage: binaries <version> <target> <bin-dir> <out-dir>"
  local version="$1" target="$2" bin_dir="$3" out_dir="$4"
  [[ -d "$bin_dir" ]] || die "bin dir not found: $bin_dir"
  mkdir -p "$out_dir"
  out_dir="$(cd "$out_dir" && pwd)"

  local name="nats-hub-${version}-${target}"
  local stage
  new_stage
  stage="$STAGE"
  mkdir -p "$stage/$name"

  # Windows binaries are <name>.exe and go into a .zip.
  local exe="" windows=0
  if [[ "$target" == *-windows-* ]]; then exe=".exe"; windows=1; fi

  local count=0 f base
  for f in "$bin_dir"/acs"$exe" "$bin_dir"/hub-*; do
    base="$(basename "$f")"
    [[ -f "$f" ]] || continue
    if (( windows )); then
      [[ "$base" == *.exe ]] || continue
    else
      # Skip cargo's side files (hub-server.d, hub-server.pdb, …).
      [[ -x "$f" && "$base" != *.* ]] || continue
    fi
    cp "$f" "$stage/$name/$base"
    count=$((count + 1))
  done
  (( count > 0 )) || die "no hub-* executables in $bin_dir"
  [[ -f "$stage/$name/hub-delegate$exe" ]] || die "hub-delegate$exe missing from $bin_dir"

  cp "$REPO_ROOT/README.md" "$stage/$name/"
  copy_license_files "$stage/$name"
  if (( windows )); then
    chmod +x "$stage/$name"/*.exe
    make_zip "$stage" "$name" "$out_dir/$name.zip"
    echo "wrote $out_dir/$name.zip ($count binaries)"
  else
    make_tarball "$stage" "$name" "$out_dir/$name.tar.gz"
    echo "wrote $out_dir/$name.tar.gz ($count binaries)"
  fi
}

# FILES.txt entries: non-empty lines, comments stripped.
remote_files() {
  sed -e 's/#.*//' -e 's/[[:space:]]*$//' "$REPO_ROOT/packaging/remote/FILES.txt" | grep -v '^$'
}

cmd_remote_bundle() {
  [[ $# -eq 2 ]] || die "usage: remote-bundle <version> <out-dir>"
  local version="$1" out_dir="$2"
  mkdir -p "$out_dir"
  out_dir="$(cd "$out_dir" && pwd)"

  local name="nats-hub-remote-${version}"
  local stage
  new_stage
  stage="$STAGE"
  mkdir -p "$stage/$name"

  local rel
  while IFS= read -r rel; do
    [[ -f "$REPO_ROOT/$rel" ]] || die "FILES.txt lists a missing file: $rel"
    mkdir -p "$stage/$name/$(dirname "$rel")"
    cp "$REPO_ROOT/$rel" "$stage/$name/$rel"
  done < <(remote_files)

  cp "$REPO_ROOT/packaging/remote/install.sh" "$stage/$name/install.sh"
  cp "$REPO_ROOT/packaging/remote/FILES.txt" "$stage/$name/FILES.txt"
  cp "$REPO_ROOT/packaging/remote/README.md" "$stage/$name/README.md"
  chmod +x "$stage/$name/install.sh"
  copy_license_files "$stage/$name"
  make_tarball "$stage" "$name" "$out_dir/$name.tar.gz"
  echo "wrote $out_dir/$name.tar.gz"
}

cmd_checksums() {
  [[ $# -eq 1 ]] || die "usage: checksums <dir>"
  local dir="$1"
  [[ -d "$dir" ]] || die "not a directory: $dir"
  local files=()
  local f
  for f in "$dir"/*.tar.gz "$dir"/*.zip; do
    [[ -f "$f" ]] && files+=("$(basename "$f")")
  done
  (( ${#files[@]} > 0 )) || die "no *.tar.gz or *.zip in $dir"

  : >"$dir/SHA256SUMS"
  for f in "${files[@]}"; do
    printf '%s  %s\n' "$(sha256_of "$dir/$f")" "$f" >>"$dir/SHA256SUMS"
  done

  # Verify what we just wrote with the same tool installers use.
  local sum name
  while read -r sum name; do
    [[ "$(sha256_of "$dir/$name")" == "$sum" ]] || die "checksum mismatch after write: $name"
  done <"$dir/SHA256SUMS"
  echo "wrote $dir/SHA256SUMS (${#files[@]} assets, verified)"
}

sub="${1:-}"
[[ -n "$sub" ]] || die "usage: package.sh {binaries|remote-bundle|checksums} ..."
shift
case "$sub" in
  binaries) cmd_binaries "$@" ;;
  remote-bundle) cmd_remote_bundle "$@" ;;
  checksums) cmd_checksums "$@" ;;
  -h|--help) awk 'NR>1 && /^#/ {sub(/^# ?/, ""); print; next} NR>1 {exit}' "${BASH_SOURCE[0]}" ;;
  *) die "unknown subcommand: $sub" ;;
esac
