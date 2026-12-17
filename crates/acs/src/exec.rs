//! One identity's NATS environment: `acs env`, `acs exec` and the process
//! handoff shared with `acs worker run`.
use crate::{
    agents,
    local::{self, State},
};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

mod powershell;

/// Auth inherited from the caller would compete with the identity's
/// credentials (nats-py sends a stray token or user alongside them).
/// The device service key is never handed to a child.
const STRIPPED_NATS: &[&str] = &[
    "NATS_USER",
    "NATS_PASSWORD",
    "NATS_TOKEN",
    "NATS_NKEY",
    "NATS_NKEYS_SEED",
];

/// The four variables clients read: tenant, URL, credential and identity.
pub fn vars(root: &Path, state: &State, id: &str) -> [(&'static str, String); 4] {
    [
        ("ACS_TENANT", state.tenant.clone()),
        ("NATS_URL", state.nats_url.clone()),
        (
            "NATS_CREDENTIALS_FILE",
            local::creds_path(root, id).to_string_lossy().into_owned(),
        ),
        ("NATS_HUB_IDENTITY", id.to_owned()),
    ]
}

pub fn apply(cmd: &mut tokio::process::Command, root: &Path, state: &State, id: &str) {
    for (key, value) in vars(root, state, id) {
        cmd.env(key, value);
    }
    for key in STRIPPED_NATS {
        cmd.env_remove(key);
    }
    cmd.env_remove("ACS_SERVICE_KEY");
}

/// Load the state and check the identity; warn when its credential lapsed.
fn load(root: &Path, identity: &str) -> Result<State> {
    let state = local::load(root)?;
    let id = agents::select(&state, Some(identity))?;
    let expires = state.agents[id].expires_at;
    if expires <= local::now() {
        eprintln!(
            "warning: {id} credential {}; start the daemon with `acs up`",
            local::expiry(expires)
        );
    }
    Ok(state)
}

/// The shell `acs env` writes for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Shell {
    /// sh, bash, zsh: `eval "$(acs env <id>)"`
    Posix,
    /// PowerShell: `acs env <id> | Out-String | Invoke-Expression`
    Powershell,
}

impl Shell {
    /// PowerShell on Windows, POSIX everywhere else.
    pub fn native() -> Self {
        if cfg!(windows) {
            Shell::Powershell
        } else {
            Shell::Posix
        }
    }
}

/// POSIX single quoting: everything is literal except `'`, written `'\''`.
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// The lines that put `vars` into a shell's environment, after clearing the
/// auth variables that would compete with the identity's credentials.
fn render(shell: Shell, vars: &[(&'static str, String)]) -> String {
    let mut out = String::new();
    match shell {
        Shell::Posix => {
            out.push_str(&format!("unset {}\n", STRIPPED_NATS.join(" ")));
            for (key, value) in vars {
                out.push_str(&format!("export {key}={}\n", quote(value)));
            }
        }
        Shell::Powershell => {
            let stripped: Vec<String> = STRIPPED_NATS.iter().map(|k| format!("Env:{k}")).collect();
            out.push_str(&format!(
                "Remove-Item -ErrorAction SilentlyContinue {}\n",
                stripped.join(", ")
            ));
            for (key, value) in vars {
                out.push_str(&format!("$env:{key} = {}\n", powershell::quote(value)));
            }
        }
    }
    out
}

/// Check the NATS URL a control plane hands out at login before it is kept:
/// it ends up in every identity's environment, in `acs env` output that is
/// `eval`ed or `Invoke-Expression`ed, and on the terminal (`acs status`).
/// One `nats`, `tls`, `ws` or `wss` URL with a host and no credentials, in
/// characters no shell or terminal treats specially. The quoting of
/// `acs env` doesn't rely on this; it is a second line of defense.
pub fn check_nats_url(url: &str) -> Result<()> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || ":/.-_[]%?=&~".contains(c);
    if url.is_empty() || url.len() > 2048 || !url.chars().all(allowed) {
        bail!("the control plane sent an invalid NATS URL (unexpected characters)");
    }
    let parsed = reqwest::Url::parse(url)
        .map_err(|_| anyhow::anyhow!("the control plane sent an invalid NATS URL"))?;
    if !matches!(parsed.scheme(), "nats" | "tls" | "ws" | "wss")
        || parsed.host_str().is_none_or(str::is_empty)
    {
        bail!("the control plane sent an invalid NATS URL (expected nats, tls, ws or wss)");
    }
    Ok(())
}

/// `acs env <id>`: lines for `eval "$(acs env <id>)"`, or for PowerShell.
pub fn print(root: &Path, identity: &str, shell: Shell) -> Result<()> {
    let state = load(root, identity)?;
    print!("{}", render(shell, &vars(root, &state, identity)));
    Ok(())
}

/// A bare command name resolves through PATH, then beside `acs` itself, so
/// `acs exec id -- hub-delegate …` works before the install dir is on PATH.
fn program(name: &str) -> PathBuf {
    let path = Path::new(name);
    if path.components().count() != 1 {
        return path.into();
    }
    // `hub-delegate` is `hub-delegate.exe` on Windows.
    let file = if cfg!(windows) && path.extension().is_none() {
        crate::platform::exe_name(name)
    } else {
        name.to_owned()
    };
    let on_path = std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|dir| dir.join(&file).is_file()));
    if !on_path {
        if let Some(sibling) = std::env::current_exe()
            .ok()
            .map(|exe| exe.with_file_name(&file))
            .filter(|p| p.is_file())
        {
            return sibling;
        }
    }
    path.into()
}

/// `acs exec <id> -- <cmd> [args…]`.
pub async fn run(root: &Path, identity: &str, command: &[String]) -> Result<()> {
    let state = load(root, identity)?;
    let (name, args) = command.split_first().context("no command given after --")?;
    let mut cmd = tokio::process::Command::new(program(name));
    cmd.args(args);
    apply(&mut cmd, root, &state, identity);
    handoff(cmd)
        .await
        .with_context(|| format!("cannot run {name}"))
}

/// Replace this process (Unix) so signals and the exit status are the child's.
pub async fn handoff(mut cmd: tokio::process::Command) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(cmd.as_std_mut().exec().into())
    }
    #[cfg(not(unix))]
    {
        let status = cmd.status().await?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// One POSIX shell word built only of `'…'` runs and `\'`, read as `sh`
    /// reads it. `None` for anything else (a space, `$`, `;`, a stray quote):
    /// text that would end the word or be expanded.
    fn sh_word(word: &str) -> Option<String> {
        let mut out = String::new();
        let mut chars = word.chars();
        while let Some(c) = chars.next() {
            match c {
                '\'' => loop {
                    match chars.next()? {
                        '\'' => break,
                        c => out.push(c),
                    }
                },
                '\\' if chars.next()? == '\'' => out.push('\''),
                _ => return None,
            }
        }
        Some(out)
    }

    proptest! {
        #![proptest_config(crate::prop_support::config())]

        /// `export K=<quoted>` under `eval` assigns exactly the value.
        #[test]
        fn quoted_values_stay_one_literal_word(value in crate::prop_support::nasty_string()) {
            prop_assert_eq!(sh_word(&quote(&value)), Some(value));
        }
    }

    #[test]
    fn quotes_for_posix_eval() {
        assert_eq!(quote("plain"), "'plain'");
        assert_eq!(quote("it's $HOME `x`"), r"'it'\''s $HOME `x`'");
    }

    #[test]
    fn renders_for_each_shell() {
        let vars = [
            ("NATS_URL", "wss://hub.example:443".to_string()),
            (
                "NATS_CREDENTIALS_FILE",
                r"C:\Users\it's me\$x.creds".to_string(),
            ),
        ];
        assert_eq!(
            render(Shell::Posix, &vars),
            "unset NATS_USER NATS_PASSWORD NATS_TOKEN NATS_NKEY NATS_NKEYS_SEED\n\
             export NATS_URL='wss://hub.example:443'\n\
             export NATS_CREDENTIALS_FILE='C:\\Users\\it'\\''s me\\$x.creds'\n"
        );
        // Single quotes are literal in PowerShell too; a quote is doubled.
        assert_eq!(
            render(Shell::Powershell, &vars),
            "Remove-Item -ErrorAction SilentlyContinue Env:NATS_USER, Env:NATS_PASSWORD, \
             Env:NATS_TOKEN, Env:NATS_NKEY, Env:NATS_NKEYS_SEED\n\
             $env:NATS_URL = 'wss://hub.example:443'\n\
             $env:NATS_CREDENTIALS_FILE = 'C:\\Users\\it''s me\\$x.creds'\n"
        );
        assert_eq!(
            Shell::native(),
            if cfg!(windows) {
                Shell::Powershell
            } else {
                Shell::Posix
            }
        );
    }

    #[test]
    fn powershell_output_is_ascii_and_keeps_typographic_quotes_inside_values() {
        let vars = [
            (
                "NATS_URL",
                "wss://h\u{2019}; Start-Process calc; \u{2019}".to_string(),
            ),
            (
                "NATS_CREDENTIALS_FILE",
                "C:\\Users\\O\u{2018}\u{2019}\u{201A}\u{201B}Brien\\b.creds".to_string(),
            ),
        ];
        let out = render(Shell::Powershell, &vars);
        assert!(out.is_ascii(), "{out}");
        assert!(out.contains(
            "$env:NATS_URL = 'wss://h' + [char]0x2019 + '; Start-Process calc; ' + [char]0x2019\n"
        ));
        assert!(out.contains(
            "$env:NATS_CREDENTIALS_FILE = 'C:\\Users\\O' + [char]0x2018 + [char]0x2019 + \
             [char]0x201A + [char]0x201B + 'Brien\\b.creds'\n"
        ));
    }

    #[test]
    fn only_plain_nats_urls_are_accepted_from_the_control_plane() {
        for ok in [
            "nats://127.0.0.1:4222",
            "tls://hub.example.com:4222",
            "wss://acs.example.com:443",
            "wss://acs.example.com/nats?region=eu&v=2",
            "ws://[::1]:8080/nats",
        ] {
            assert!(check_nats_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "wss://h\u{2019}; Start-Process calc; \u{2019}",
            "wss://h'; touch /tmp/x; '",
            "wss://hub.example:443\n$env:X = 1",
            "wss://hub.example:443 ; calc",
            "wss://h`$(calc)`",
            "wss://user:secret@hub.example:443",
            "https://hub.example",
            "nats://",
            "nats:hub",
            "nats://a:4222,nats://b:4222",
            "wss://h\u{1b}]0;title\u{7}",
        ] {
            assert!(check_nats_url(bad).is_err(), "{bad:?}");
        }
        assert!(check_nats_url(&format!("wss://{}", "a".repeat(2050))).is_err());
    }
}
