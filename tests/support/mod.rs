//! Paths to the workspace binaries built by scripts/dev/with_stack.sh.
//!
//! These tests drive client binaries (`hub-delegate`, `hub-worker`, …) that
//! belong to another workspace package, so cargo sets no
//! `CARGO_BIN_EXE_<name>` for them. Cargo puts every finished binary in the
//! profile directory (`target/<profile>/`, or `target/<triple>/<profile>/`).
//!
//! Where the *test* executable sits relative to that directory is a cargo
//! implementation detail, and it has changed: `<profile>/deps/<test>-<hash>`
//! up to cargo 1.99, `<profile>/build/<pkg>/<hash>/out/<test>-<hash>` since
//! 1.100. So the binary is searched for in the test executable's ancestors
//! instead of at a fixed number of `parent()` steps.

use std::path::{Path, PathBuf};

/// The built `name` binary (`hub-delegate`, `hub-server`, …).
pub fn client_bin(name: &str) -> PathBuf {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let exe = std::env::current_exe().expect("integration test executable");
    if let Some(found) = exe
        .ancestors()
        .skip(1)
        .find_map(|dir| binary_in(dir, &file))
    {
        return found;
    }
    // A separate `build.build-dir` keeps test executables outside the target
    // directory, so fall back to the usual profile directories.
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let targets = [
        std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from),
        Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("target")),
    ];
    targets
        .iter()
        .flatten()
        .find_map(|target| binary_in(&target.join(profile), &file))
        .unwrap_or_else(|| {
            panic!(
                "{file} not found above {} or in the target directory; build it first \
                 (scripts/dev/with_stack.sh runs `cargo build --workspace --bins`)",
                exe.display()
            )
        })
}

/// `dir/file` when it is a regular file. A directory of that name does not
/// count: the build directory has one per package, for example `build/acs/`.
fn binary_in(dir: &Path, file: &str) -> Option<PathBuf> {
    let candidate = dir.join(file);
    candidate.is_file().then_some(candidate)
}
