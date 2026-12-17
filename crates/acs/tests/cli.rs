use std::{
    path::Path,
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

fn acs(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_acs"))
        .args(args)
        .env("ACS_HOME", home)
        .env("ACS_NO_KEYRING", "1")
        .env_remove("ACS_SERVER")
        .output()
        .unwrap()
}

/// A logged-in device without a control plane: `me` is current, `old` lapsed.
fn device() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    device_at(root.path(), "wss://nats.example:443");
    root
}

/// The state of `device()`, written to `home` with this tenant NATS URL.
fn device_at(home: &Path, nats_url: &str) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let state = serde_json::json!({
        "server": "https://acs.example", "tenant": "T", "device": "d",
        "nats_url": nats_url, "access_token": "token-must-not-print",
        "access_expires_at": 0, "agents": {
            "me": {"role": "orchestrator", "public_key": "U1", "expires_at": now + 23 * 3600 + 60},
            "old": {"role": "worker", "public_key": "U2", "expires_at": now - 600}}});
    std::fs::create_dir_all(home.join("tenants/T")).unwrap();
    std::fs::write(
        home.join("tenants/T/state.json"),
        serde_json::json!({"nats_url":state["nats_url"], "agents":state["agents"]}).to_string(),
    )
    .unwrap();
    let mut device = state;
    device.as_object_mut().unwrap().remove("agents");
    device["tenants"] = serde_json::json!([{"tenant":"T","personal":true}]);
    std::fs::write(home.join("device.json"), device.to_string()).unwrap();
    std::fs::write(home.join("current"), "T").unwrap();
}

/// Where `acs` says an identity's credential file is. `acs` prints a Windows
/// path without the verbatim `\\?\` prefix that `canonicalize` puts on it:
/// the prefixed form can't be pasted into every program.
fn creds_path(root: &Path, identity: &str) -> String {
    let full = root.canonicalize().unwrap();
    let shown = full.to_str().unwrap();
    let shown = shown.strip_prefix(r"\\?\").unwrap_or(shown);
    Path::new(shown)
        .join("tenants")
        .join("T")
        .join("creds")
        .join(format!("{identity}.creds"))
        .display()
        .to_string()
}

#[test]
fn credentials_are_never_echoed_in_parser_errors_or_status() {
    let root = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_acs"))
        .args([
            "login",
            "--server",
            "http://foreign.example",
            "--key",
            "secret-service-key",
        ])
        .env("ACS_HOME", root.path())
        .env("ACS_NO_KEYRING", "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(text.contains("HTTPS"));
    assert!(!text.contains("secret-service-key"));
}

#[test]
fn login_defaults_to_the_hosted_server() {
    let root = tempfile::tempdir().unwrap();
    let help = acs(root.path(), &["login", "--help"]);
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(
        text.contains("[default: https://acs.agentmemorylabs.com]"),
        "{text}"
    );
}

#[test]
fn status_shows_expiry_as_rfc3339_and_relative_time() {
    let root = device();
    let out = acs(root.path(), &["status"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    let me = text.lines().find(|l| l.starts_with("me:")).unwrap();
    assert!(
        me.contains("credential expires 20") && me.ends_with("Z (in 23h)"),
        "{me}"
    );
    let old = text.lines().find(|l| l.starts_with("old:")).unwrap();
    assert!(old.ends_with("Z (10m ago)"), "{old}");
    assert!(!text.contains("token-must-not-print"));
}

#[test]
fn env_prints_eval_ready_exports_for_one_identity() {
    let root = device();
    let out = acs(root.path(), &["env", "--shell", "posix", "me"]);
    assert!(out.status.success());
    let script = String::from_utf8(out.stdout).unwrap();
    let creds = creds_path(root.path(), "me");
    for line in [
        "export NATS_URL='wss://nats.example:443'".to_owned(),
        format!("export NATS_CREDENTIALS_FILE='{creds}'"),
        "export NATS_HUB_IDENTITY='me'".to_owned(),
    ] {
        assert!(script.lines().any(|l| l == line), "{line} not in {script}");
    }
    // The output really is eval-able by a POSIX shell, and clears stray auth.
    #[cfg(unix)]
    {
        let shell = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "{script}\nprintf '%s|%s|%s' \"$NATS_URL\" \"$NATS_HUB_IDENTITY\" \"${{NATS_TOKEN-unset}}\""
            ))
            .env("NATS_TOKEN", "stale")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&shell.stdout),
            "wss://nats.example:443|me|unset"
        );
        // POSIX is what a Unix `acs env` writes when it isn't told.
        let default = acs(root.path(), &["env", "me"]);
        assert_eq!(String::from_utf8(default.stdout).unwrap(), script);
    }
    assert!(!acs(root.path(), &["env", "nobody"]).status.success());
}

#[test]
fn env_writes_powershell_on_request() {
    let root = device();
    let out = acs(root.path(), &["env", "--shell", "powershell", "me"]);
    assert!(out.status.success());
    let script = String::from_utf8(out.stdout).unwrap();
    let creds = creds_path(root.path(), "me");
    let lines: Vec<&str> = script.lines().collect();
    assert_eq!(
        lines[0],
        "Remove-Item -ErrorAction SilentlyContinue Env:NATS_USER, Env:NATS_PASSWORD, \
         Env:NATS_TOKEN, Env:NATS_NKEY, Env:NATS_NKEYS_SEED"
    );
    for line in [
        "$env:ACS_TENANT = 'T'".to_owned(),
        "$env:NATS_URL = 'wss://nats.example:443'".to_owned(),
        format!("$env:NATS_CREDENTIALS_FILE = '{creds}'"),
        "$env:NATS_HUB_IDENTITY = 'me'".to_owned(),
    ] {
        assert!(lines.contains(&line.as_str()), "{line} not in {script}");
    }
    assert!(!script.contains("export "));
    let bad = acs(root.path(), &["env", "--shell", "fish", "me"]);
    assert!(!bad.status.success());
}

/// The value of a PowerShell expression made of `'…'` strings (`''` for a
/// quote) and `[char]0xNNNN`, joined by ` + `: the only forms `acs env`
/// writes. `None` for anything else.
fn powershell_value(expr: &str) -> Option<String> {
    let mut units = Vec::new();
    for term in expr.split(" + ") {
        if let Some(hex) = term.strip_prefix("[char]0x") {
            units.push(u16::from_str_radix(hex, 16).ok()?);
        } else {
            let inner = term.strip_prefix('\'')?.strip_suffix('\'')?;
            if inner.replace("''", "").contains('\'') {
                return None; // a lone quote would end the string
            }
            units.extend(inner.replace("''", "'").encode_utf16());
        }
    }
    String::from_utf16(&units).ok()
}

/// A hostile control plane's NATS URL and a profile path with typographic
/// quotes (`O’Brien`): `acs env` hands both over as plain values. Its
/// PowerShell output is ASCII, so the console code page can't garble it;
/// on Windows a real PowerShell runs it the documented way.
#[test]
fn env_values_with_typographic_quotes_cannot_break_out_of_either_shell() {
    let root = tempfile::tempdir().unwrap();
    let home = root
        .path()
        .join("O\u{2019}Brien \u{2018}x\u{2019} \u{201A}y\u{201B}");
    let marker = root.path().join("pwned");
    let url = format!(
        "wss://h\u{2019}; New-Item -ItemType File -Path '{}'; \u{2019}",
        marker.display()
    );
    std::fs::create_dir(&home).unwrap();
    device_at(&home, &url);
    let creds = creds_path(&home, "me");

    let out = acs(&home, &["env", "--shell", "powershell", "me"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let script = String::from_utf8(out.stdout).unwrap();
    assert!(script.is_ascii(), "{script}");
    let value = |name: &str| {
        let prefix = format!("$env:{name} = ");
        let line = script.lines().find_map(|l| l.strip_prefix(prefix.as_str()));
        powershell_value(line.unwrap_or_else(|| panic!("no {name} in {script}")))
    };
    assert_eq!(value("NATS_URL").as_deref(), Some(url.as_str()), "{script}");
    assert_eq!(
        value("NATS_CREDENTIALS_FILE"),
        Some(creds.clone()),
        "{script}"
    );
    for q in ["0x2018", "0x2019", "0x201A", "0x201B"] {
        assert!(
            script.contains(&format!("[char]{q}")),
            "{q} missing from {script}"
        );
    }

    #[cfg(unix)]
    {
        // POSIX shells give the typographic quotes no meaning at all.
        let posix = acs(&home, &["env", "--shell", "posix", "me"]);
        let script = String::from_utf8(posix.stdout).unwrap();
        let shell = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "{script}\nprintf '%s|%s' \"$NATS_URL\" \"$NATS_CREDENTIALS_FILE\""
            ))
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(shell.stdout).unwrap(),
            format!("{url}|{creds}")
        );
    }
    #[cfg(windows)]
    {
        use base64::Engine;
        let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
        let exe = env!("CARGO_BIN_EXE_acs").replace('\'', "''");
        let check = format!(
            "& '{exe}' env --shell powershell me | Out-String | Invoke-Expression; \
             $utf8 = [Text.Encoding]::UTF8; \
             if ($env:NATS_URL -ceq $utf8.GetString([Convert]::FromBase64String('{}'))) {{ 'url ok' }}; \
             if ($env:NATS_CREDENTIALS_FILE -ceq $utf8.GetString([Convert]::FromBase64String('{}'))) {{ 'creds ok' }}",
            b64(&url),
            b64(&creds),
        );
        let ps = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &check])
            .env("ACS_HOME", &home)
            .env("ACS_NO_KEYRING", "1")
            .env_remove("ACS_SERVER")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&ps.stdout);
        assert!(
            text.contains("url ok") && text.contains("creds ok"),
            "{text}\n{}",
            String::from_utf8_lossy(&ps.stderr)
        );
    }
    assert!(!marker.exists(), "the URL's payload ran");
}

/// The daemon stops when asked through its stop file. That is how
/// `acs down` reaches it where there is no SIGTERM to send (Windows).
#[test]
fn the_daemon_stops_on_its_stop_file_and_ignores_a_stale_one() {
    use std::time::{Duration, Instant};
    let root = device();
    // Only the identity whose credential is fresh: nothing to renew, so the
    // daemon never calls the (nonexistent) control plane.
    let tenant = root.path().join("tenants/T/state.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&tenant).unwrap()).unwrap();
    state["agents"].as_object_mut().unwrap().remove("old");
    std::fs::write(&tenant, state.to_string()).unwrap();
    // Left behind by a daemon that died: must not stop the next one.
    std::fs::write(root.path().join("daemon.stop"), "stop").unwrap();

    let mut daemon = Command::new(env!("CARGO_BIN_EXE_acs"))
        .args(["up", "--foreground"])
        .env("ACS_HOME", root.path())
        .env("ACS_NO_KEYRING", "1")
        .env_remove("ACS_SERVER")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let wait_for = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let pid_file = root.path().join("daemon.pid");
    let stop_file = root.path().join("daemon.stop");
    wait_for("the daemon to start", &|| pid_file.exists());
    assert!(!stop_file.exists(), "the stale request was not cleared");
    // Still running a couple of ticks later.
    std::thread::sleep(Duration::from_millis(2500));
    assert!(
        daemon.try_wait().unwrap().is_none(),
        "the daemon stopped by itself"
    );
    assert!(
        String::from_utf8_lossy(&acs(root.path(), &["status"]).stdout).contains("Daemon: running")
    );

    std::fs::write(&stop_file, "stop").unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = daemon.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = daemon.kill();
            panic!("the daemon ignored its stop file");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status:?}");
    assert!(!pid_file.exists() && !stop_file.exists());
    assert!(
        String::from_utf8_lossy(&acs(root.path(), &["status"]).stdout).contains("Daemon: stopped")
    );
}

#[cfg(unix)] // drives `sh`
#[test]
fn exec_runs_a_command_as_the_identity_and_keeps_its_exit_status() {
    let root = device();
    let out = Command::new(env!("CARGO_BIN_EXE_acs"))
        .args(["exec", "old", "--", "sh", "-c"])
        .arg("printf '%s|%s|%s|%s' \"$NATS_URL\" \"$NATS_HUB_IDENTITY\" \"${NATS_TOKEN-unset}\" \"${ACS_SERVICE_KEY-unset}\"; exit 7")
        .env("ACS_HOME", root.path())
        .env("NATS_TOKEN", "stale")
        .env("NATS_USER", "stale")
        .env("ACS_SERVICE_KEY", "must-not-be-inherited")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "wss://nats.example:443|old|unset|unset"
    );
    // `old` lapsed: the caller is told how to fix it.
    assert!(String::from_utf8_lossy(&out.stderr).contains("acs up"));
    assert!(!acs(root.path(), &["exec", "me"]).status.success());
    let missing = acs(
        root.path(),
        &["exec", "me", "--", "no-such-command-acs-test"],
    );
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("cannot run no-such-command-acs-test")
    );
}
