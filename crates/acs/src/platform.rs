//! The few places where Windows and Unix differ: where the home directory
//! is, what the Python interpreter and a venv's interpreter are called, how
//! an executable is named, what can be fsynced, and how a directory is made
//! private.
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

#[cfg(windows)]
mod acl;

/// The interpreter to create a venv with: `python3` on Unix. Windows
/// installers provide `python`, and `python3` there is a Store alias.
pub const SYSTEM_PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

/// The interpreter inside a venv: `bin/python`, or `Scripts\python.exe`.
pub fn venv_python(venv: &Path) -> PathBuf {
    if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    }
}

/// `name` as an executable file name: `hub-worker`, or `hub-worker.exe`.
pub fn exe_name(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// The user's home directory: `HOME`, or `USERPROFILE` on Windows.
pub fn home() -> Result<PathBuf> {
    home_from(|name| std::env::var_os(name))
}

fn home_from(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Result<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["HOME", "USERPROFILE"]
    } else {
        &["HOME"]
    };
    names
        .iter()
        .filter_map(|name| var(name))
        .find(|value| !value.is_empty())
        .map(PathBuf::from)
        .with_context(|| format!("{} is unset", names.join(" and ")))
}

/// This machine's name, for the default device name. Empty when unknown.
pub async fn hostname() -> String {
    #[cfg(unix)]
    {
        if let Ok(name) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
            return name;
        }
        // An absolute path: nothing on PATH gets to answer for the system.
        tokio::process::Command::new("/bin/hostname")
            .output()
            .await
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .unwrap_or_default()
    }
    #[cfg(not(unix))]
    {
        std::env::var("COMPUTERNAME").unwrap_or_default()
    }
}

/// `path` resolved like `Path::canonicalize`, but without Windows' verbatim
/// prefix when the plain form means the same: `C:\Users\me`, not
/// `\\?\C:\Users\me`. These paths go into environment variables and agent
/// configs, and many programs can't open a verbatim path.
pub fn canonical(path: &Path) -> std::io::Result<PathBuf> {
    Ok(without_verbatim_prefix(path.canonicalize()?))
}

/// Strip `\\?\` from a drive path that is short enough to work without it.
/// UNC (`\\?\UNC\…`) and long paths keep the prefix they need.
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    const MAX_PLAIN: usize = 259; // MAX_PATH without the terminating NUL
    let Some(text) = path.to_str() else {
        return path;
    };
    match text.strip_prefix(r"\\?\") {
        Some(rest)
            if rest.len() <= MAX_PLAIN
                && rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                && rest[1..].starts_with(r":\") =>
        {
            PathBuf::from(rest)
        }
        _ => path,
    }
}

/// Make `dir`, the root of `acs`'s state, private to this user: mode `0700`
/// on Unix, a protected DACL on Windows (see `acl`). Everything `acs` keeps
/// below it (nkey seeds, the refresh token, `daemon.stop`) is then out of
/// other local users' reach, wherever `ACS_HOME` puts it.
pub fn make_private(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    acl::private_dir(dir)?;
    Ok(())
}

/// Flush a directory entry (a rename, a new file) to disk. Unix only:
/// Windows can't open a directory as a file, and NTFS journals renames.
pub fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_the_platform() {
        let venv = Path::new("base").join(".venv");
        if cfg!(windows) {
            assert_eq!(SYSTEM_PYTHON, "python");
            assert_eq!(venv_python(&venv), venv.join("Scripts").join("python.exe"));
            assert_eq!(exe_name("hub-worker"), "hub-worker.exe");
        } else {
            assert_eq!(SYSTEM_PYTHON, "python3");
            assert_eq!(venv_python(&venv), venv.join("bin").join("python"));
            assert_eq!(exe_name("hub-worker"), "hub-worker");
        }
    }

    #[test]
    fn home_comes_from_the_environment_and_empty_values_do_not_count() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| std::ffi::OsString::from(v))
            }
        };
        assert_eq!(
            home_from(env(&[("HOME", "/home/me")])).unwrap(),
            PathBuf::from("/home/me")
        );
        assert!(home_from(env(&[])).is_err());
        assert!(home_from(env(&[("HOME", "")])).is_err());
        let profile = home_from(env(&[("USERPROFILE", "C:\\Users\\me")]));
        // USERPROFILE is only a home on Windows.
        assert_eq!(profile.is_ok(), cfg!(windows));
    }

    #[test]
    fn verbatim_drive_paths_lose_their_prefix_and_others_keep_it() {
        let plain = |s: &str| without_verbatim_prefix(PathBuf::from(s));
        assert_eq!(
            plain(r"\\?\C:\Users\me\.config\acs"),
            PathBuf::from(r"C:\Users\me\.config\acs")
        );
        assert_eq!(plain(r"\\?\z:\tmp"), PathBuf::from(r"z:\tmp"));
        // Not a drive path, or too long to work without the prefix.
        for kept in [
            r"\\?\UNC\server\share\acs".to_string(),
            r"\\?\Volume{b75e2c83-0000-0000-0000-602f00000000}\acs".to_string(),
            format!(r"\\?\C:\{}", "a".repeat(300)),
            r"C:\Users\me".to_string(),
            "/home/me/.config/acs".to_string(),
        ] {
            assert_eq!(plain(&kept), PathBuf::from(&kept));
        }
        let dir = tempfile::tempdir().unwrap();
        let resolved = canonical(dir.path()).unwrap();
        assert!(resolved.is_absolute() && resolved.is_dir());
        assert!(!resolved.to_string_lossy().starts_with(r"\\?\"));
        assert!(canonical(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn a_directory_can_be_synced_and_a_missing_one_cannot_on_unix() {
        let dir = tempfile::tempdir().unwrap();
        sync_dir(dir.path()).unwrap();
        assert_eq!(sync_dir(&dir.path().join("missing")).is_err(), cfg!(unix));
    }
}
