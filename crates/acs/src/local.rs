//! Private local state. Tokens and complete credentials are atomically replaced.
use anyhow::{bail, Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize, Clone)]
pub struct Agent {
    pub role: String,
    pub public_key: String,
    pub expires_at: u64,
    /// The agent client sent at registration (`claude-code`, `codex`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct State {
    pub server: String,
    pub tenant: String,
    pub device: String,
    #[serde(default)]
    pub device_name: Option<String>,
    pub nats_url: String,
    pub access_token: String,
    pub access_expires_at: u64,
    pub agents: BTreeMap<String, Agent>,
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// RFC 3339 UTC for Unix seconds (days-to-civil, H. Hinnant; no time crate).
pub fn rfc3339(secs: u64) -> String {
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

/// Coarse duration: 45s, 59m, 23h, 3d.
fn span(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3_600 => format!("{}m", s / 60),
        s if s < 2 * 86_400 => format!("{}h", s / 3_600),
        s => format!("{}d", s / 86_400),
    }
}

/// Credential expiry as `expires <RFC 3339> (in 23h)` or `expired … (3h ago)`.
pub fn expiry(at: u64) -> String {
    let now = now();
    match at {
        0 => "not issued yet".into(),
        at if at > now => format!("expires {} (in {})", rfc3339(at), span(at - now)),
        at => format!("expired {} ({} ago)", rfc3339(at), span(now - at)),
    }
}

pub fn home() -> Result<PathBuf> {
    crate::platform::home()
}

pub fn root() -> Result<PathBuf> {
    let root = match std::env::var_os("ACS_HOME") {
        Some(path) => PathBuf::from(path),
        None => home()?.join(".config/acs"),
    };
    fs::create_dir_all(&root)?;
    crate::platform::make_private(&root)?;
    Ok(crate::platform::canonical(&root)?)
}

pub fn private_dir(path: &Path) -> Result<()> {
    if !path.exists() {
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                private_dir(parent)?;
            }
        }
        fs::create_dir(path)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    replace(path, bytes, false)
}

fn replace(path: &Path, bytes: &[u8], private: bool) -> Result<()> {
    let parent = path.parent().context("file must have a parent")?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".acs-{}-{:016x}.tmp",
        std::process::id(),
        rand::random::<u64>()
    ));
    let result = (|| {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&temp)?;
        if !private {
            if let Ok(meta) = fs::metadata(path) {
                file.set_permissions(meta.permissions())?;
            }
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        crate::platform::sync_dir(parent)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

pub fn atomic_private(path: &Path, bytes: &[u8]) -> Result<()> {
    private_dir(path.parent().context("file must have a parent")?)?;
    replace(path, bytes, true)
}

pub fn lock(root: &Path, name: &str) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(root.join(name))?;
    file.try_lock_exclusive()
        .context("another acs operation is running; retry shortly")?;
    Ok(file)
}

pub fn load(root: &Path) -> Result<State> {
    crate::tenants::load(root)
}

pub fn save(root: &Path, state: &State) -> Result<()> {
    crate::tenants::save(root, state)
}

fn entry(root: &Path) -> Result<keyring::Entry> {
    let root = crate::tenants::device_root(root);
    Ok(keyring::Entry::new("acs-device", &root.to_string_lossy())?)
}

pub fn store_refresh(root: &Path, token: &str) -> Result<()> {
    let root = crate::tenants::device_root(root);
    // Write the crash-safe fallback first; remove it only after keychain success.
    atomic_private(&root.join("refresh.token"), token.as_bytes())?;
    if std::env::var_os("ACS_NO_KEYRING").is_none() {
        if let Ok(entry) = entry(root) {
            if entry.set_password(token).is_ok() {
                atomic_private(&root.join("keychain.used"), b"keychain")?;
                fs::remove_file(root.join("refresh.token"))?;
                return Ok(());
            }
        }
        eprintln!("OS keychain unavailable; using private 0600 refresh-token file");
    }
    Ok(())
}

pub fn refresh(root: &Path) -> Result<String> {
    let root = crate::tenants::device_root(root);
    // A file wins if a previous keychain write failed during rotation.
    if let Ok(token) = fs::read_to_string(root.join("refresh.token")) {
        return Ok(token);
    }
    entry(root)?
        .get_password()
        .context("device refresh token unavailable; log in again")
}

pub fn clear(root: &Path) -> Result<()> {
    crate::migration::sweep(root)?;
    if root.join("keychain.used").exists() {
        let entry = entry(root)?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => (),
            Err(_) => {
                bail!("cannot remove keychain credential; unlock the keychain and retry logout")
            }
        }
    }
    let creds = root.join("creds");
    if creds.is_symlink() {
        fs::remove_file(&creds)?;
    }
    if root.join("tenants").exists() {
        fs::remove_dir_all(root.join("tenants"))?;
    }
    if creds.exists() {
        fs::remove_dir_all(creds)?;
    }
    for name in [
        "refresh.token",
        "keychain.used",
        "state.json",
        "state.json.bak",
        "device.json",
        "current",
        "logout.revoked",
    ] {
        let path = root.join(name);
        if path.exists() {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

pub fn creds_path(root: &Path, id: &str) -> PathBuf {
    root.join("creds").join(format!("{id}.creds"))
}

/// Base64url text: an nkey seed, or one segment of a JWT.
fn base64url(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The credential file NATS clients read. A newline in a value could add a
/// second seed block, which `seed()` and every client would read instead.
fn creds_text(jwt: &str, seed: &str) -> Result<String> {
    if !base64url(seed) {
        bail!("invalid nkey seed");
    }
    Ok(format!("-----BEGIN NATS USER JWT-----\n{jwt}\n------END NATS USER JWT------\n\n-----BEGIN USER NKEY SEED-----\n{seed}\n------END USER NKEY SEED------\n"))
}

/// Replace `id`'s credential; the JWT must be three base64url segments.
pub fn write_creds(root: &Path, id: &str, jwt: &str, seed: &str) -> Result<()> {
    if jwt.split('.').count() != 3 || !jwt.split('.').all(base64url) {
        bail!("invalid credential JWT");
    }
    atomic_private(&creds_path(root, id), creds_text(jwt, seed)?.as_bytes())
}

/// Create a new identity's credential file: its seed, and PENDING until the
/// control plane issues a JWT. Never replaces a file: on a case-insensitive
/// file system (macOS) `Bot.creds` is `bot.creds`.
pub fn create_creds(root: &Path, id: &str, seed: &str) -> Result<()> {
    let text = creds_text("PENDING", seed)?;
    let path = creds_path(root, id);
    private_dir(path.parent().context("file must have a parent")?)?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    // Claim the name, then fill it atomically like every credential.
    if let Err(e) = opts.open(&path) {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            bail!(
                "{} already exists; remove it if no identity on this device uses it",
                path.display()
            );
        }
        return Err(e.into());
    }
    let written = atomic_private(&path, text.as_bytes());
    if written.is_err() {
        let _ = fs::remove_file(&path);
    }
    written
}

pub fn seed(root: &Path, id: &str) -> Result<String> {
    let text = fs::read_to_string(creds_path(root, id))?;
    text.lines()
        .skip_while(|l| !l.contains("BEGIN USER NKEY SEED"))
        .nth(1)
        .map(str::to_owned)
        .context("invalid local credential file")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_writes_create_replace_and_leave_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        // A new file in directories that don't exist yet, then a replacement.
        let path = dir.path().join("a").join("b").join("config.json");
        atomic(&path, b"first").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");
        atomic(&path, b"second, longer").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second, longer");
        let secret = dir.path().join("private").join("refresh.token");
        atomic_private(&secret, b"token").unwrap();
        atomic_private(&secret, b"rotated").unwrap();
        assert_eq!(fs::read(&secret).unwrap(), b"rotated");
        for parent in [path.parent().unwrap(), secret.parent().unwrap()] {
            let names: Vec<_> = fs::read_dir(parent)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(names.len(), 1, "temp file left behind: {names:?}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            // Private files and their directory, whatever the umask.
            assert_eq!(mode(&secret), 0o600);
            assert_eq!(mode(secret.parent().unwrap()), 0o700);
            // A replaced file keeps the mode its owner gave it.
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
            atomic(&path, b"third").unwrap();
            assert_eq!(mode(&path), 0o640);
        }
    }

    #[test]
    fn logout_clears_interrupted_migration_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join(".migrate-123")).unwrap();
        fs::write(root.join(".migrate-123/seed"), "secret").unwrap();
        fs::write(root.join("state.json"), "obsolete").unwrap();
        fs::write(root.join("state.json.bak"), "backup").unwrap();
        clear(root).unwrap();
        assert!(!root.join(".migrate-123").exists());
        assert!(!root.join("state.json").exists());
        assert!(!root.join("state.json.bak").exists());
    }

    #[test]
    fn formats_expiry_as_rfc3339_and_relative_time() {
        for (secs, text) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (1_709_164_800, "2024-02-29T00:00:00Z"),
            (1_793_750_400, "2026-11-04T00:00:00Z"),
            (4_102_444_799, "2099-12-31T23:59:59Z"),
        ] {
            assert_eq!(rfc3339(secs), text);
        }
        assert_eq!(span(45), "45s");
        assert_eq!(span(59 * 60 + 59), "59m");
        assert_eq!(span(23 * 3_600 + 59 * 60), "23h");
        assert_eq!(span(3 * 86_400), "3d");
        let soon = expiry(now() + 23 * 3_600 + 30);
        assert!(
            soon.starts_with("expires 20") && soon.ends_with("(in 23h)"),
            "{soon}"
        );
        assert!(expiry(now() - 120).ends_with("(2m ago)"));
        assert_eq!(expiry(0), "not issued yet");
    }
}

#[cfg(test)]
mod props;
