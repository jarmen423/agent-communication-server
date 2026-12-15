use super::*;

#[test]
fn provider_names_follow_the_control_plane_rule() {
    for ok in [
        "claude-code",
        "codex",
        "hermes",
        "claude.ai",
        "0x",
        "a",
        &"a".repeat(51),
    ] {
        check_provider(ok).unwrap();
    }
    for bad in [
        "",
        "Claude",
        "-x",
        ".x",
        "_x",
        "a b",
        "a/b",
        "a:b",
        "é",
        &"a".repeat(52),
    ] {
        assert!(check_provider(bad).is_err(), "accepted {bad:?}");
    }
}

#[test]
fn rejects_reserved_components_and_api_namespaces() {
    for name in [
        "hub-server",
        "hub-orchestrator",
        "hub-locks",
        "visualizer",
        "wave",
        "session",
        "agent",
        "history",
        "thread",
        "envelope",
        "stats",
        "ping",
        "backup",
        "lock",
    ] {
        assert!(
            check_id(name).is_err(),
            "reserved identity accepted: {name}"
        );
    }
    for name in ["bot", "Lock", "hub-locks-1", "worker_42"] {
        check_id(name).unwrap();
    }
    for name in ["", "a.b", "*", "../bad"] {
        assert!(check_id(name).is_err());
    }
}

use crate::prop_support::{config, nasty_string};
use proptest::prelude::*;
use std::path::Component;

/// `^[a-z0-9][a-z0-9._-]{0,50}$`, counted in characters.
fn provider_rule(p: &str) -> bool {
    let tail = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || ".-_".contains(c);
    let mut chars = p.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && p.chars().count() <= 51
        && chars.all(tail)
}

proptest! {
    #![proptest_config(config())]

    /// An accepted identity names one file directly in `<root>/creds`.
    #[test]
    fn accepted_identities_stay_in_the_creds_directory(
        id in prop_oneof![
            nasty_string(),
            "[A-Za-z0-9_-]{1,16}",
            "[A-Za-z0-9_-]{126,130}",
            "[A-Za-z0-9_./\\\\-]{1,8}",
        ],
    ) {
        if check_id(&id).is_ok() {
            let (root, creds) = (Path::new("/acs/tenants/T"), Path::new("/acs/tenants/T/creds"));
            let path = local::creds_path(root, &id);
            prop_assert_eq!(path.parent(), Some(creds));
            let file = format!("{id}.creds");
            let rest: Vec<_> = path.strip_prefix(root).unwrap().components().collect();
            prop_assert_eq!(rest, vec![Component::Normal("creds".as_ref()), Component::Normal(file.as_ref())]);
            prop_assert!(id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)));
        }
    }

    #[test]
    fn providers_follow_the_control_plane_rule(
        p in prop_oneof![
            nasty_string(),
            "[a-z0-9][a-z0-9._-]{0,50}",
            "[a-z0-9][a-z0-9._-]{49,52}",
            "[a-z0-9._-]{0,53}",
            "[a-z0-9][a-zA-Z0-9._-]{0,52}",
        ],
    ) {
        prop_assert_eq!(check_provider(&p).is_ok(), provider_rule(&p), "{:?}", p);
    }
}

/// A device logged in to `server` with tenant `T` holding `agents`. Its
/// access token is fresh, so nothing asks the keychain for a refresh token.
fn device(server: &str, agents: serde_json::Value) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let tenant = dir.path().join("tenants").join("T");
    std::fs::create_dir_all(&tenant).unwrap();
    let nats = "nats://127.0.0.1:4222";
    let state = json!({"nats_url": nats, "agents": agents});
    std::fs::write(tenant.join("state.json"), state.to_string()).unwrap();
    let device = json!({
        "server": server, "tenant": "T", "device": "d", "nats_url": nats,
        "access_token": "token", "access_expires_at": local::now() + 3_600,
        "tenants": [{"tenant": "T", "personal": true}],
    });
    std::fs::write(dir.path().join("device.json"), device.to_string()).unwrap();
    (dir, tenant)
}

/// A loopback control plane nothing listens on: every request fails at once.
fn unreachable() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

fn pending(seed: &str) -> String {
    format!(
        "-----BEGIN NATS USER JWT-----\nPENDING\n------END NATS USER JWT------\n\n\
         -----BEGIN USER NKEY SEED-----\n{seed}\n------END USER NKEY SEED------\n"
    )
}

#[tokio::test]
async fn add_refuses_an_identity_that_differs_from_a_configured_one_only_in_case() {
    // Regression: on a case-insensitive file system (macOS) `Bot.creds`
    // is `bot.creds`, so adding `Bot` replaced `bot`'s key with its own.
    let bot = json!({"bot": {"role": "worker", "public_key": "UBOT", "expires_at": 0}});
    let (_dir, root) = device(&unreachable(), bot);
    for id in ["Bot", "BOT", "bOT"] {
        let err = add(&root, id, "worker", None).await.unwrap_err();
        assert!(err.to_string().contains("only in case"), "{id}: {err}");
    }
    let err = add(&root, "bot", "worker", None).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "identity already configured on this device"
    );
    assert!(!root.join("creds").exists());
}

#[tokio::test]
async fn add_never_replaces_an_existing_credential_file() {
    // Regression: the new key was renamed over whatever file had the name
    // (on macOS, another identity's), then deleted when registration failed.
    let (_dir, root) = device(&unreachable(), json!({}));
    let path = local::creds_path(&root, "bot");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "another identity's credential").unwrap();
    let err = add(&root, "bot", "worker", None).await.unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");
    let kept = std::fs::read_to_string(&path).unwrap();
    assert_eq!(kept, "another identity's credential");
}

#[tokio::test]
async fn add_keeps_its_new_key_in_a_private_pending_file_and_registers_it() {
    // Only the registration is answered: the credential request fails.
    let (api, requests) = crate::api::tests::mock(vec![crate::api::tests::response(
        200,
        "",
        r#"{"tenant":"T"}"#,
    )])
    .await;
    let (_dir, root) = device(&api.server, json!({}));
    add(&root, "bot", "worker", Some("codex"))
        .await
        .unwrap_err();
    let seed = local::seed(&root, "bot").unwrap();
    let path = local::creds_path(&root, "bot");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), pending(&seed));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let public = nkeys::KeyPair::from_seed(&seed).unwrap().public_key();
    assert!(requests.await.unwrap()[0].contains(&public));
    assert_eq!(local::load(&root).unwrap().agents["bot"].public_key, public);
}

/// A user JWT with these claims. Only the claims matter to `refresh`.
fn jwt(claims: serde_json::Value) -> String {
    use base64::Engine;
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    format!("eyJ0eXAiOiJKV1QiLCJhbGciOiJlZDI1NTE5LW5rZXkifQ.{claims}.c2lnbmF0dXJl")
}

/// Refresh `bot`, whose PENDING file holds a fresh seed, against a control
/// plane that answers with the JWT `issue(public key)`. Returns the result,
/// the seed, and the tenant directory (alive while the `TempDir` is).
async fn refresh_with(
    issue: impl FnOnce(&str) -> String,
) -> (Result<()>, String, std::path::PathBuf, tempfile::TempDir) {
    let key = nkeys::KeyPair::new_user();
    let (seed, public) = (key.seed().unwrap(), key.public_key());
    let body = json!({"tenant": "T", "jwt": issue(&public), "expires_at": local::now() + 600});
    let (api, _requests) = crate::api::tests::mock(vec![crate::api::tests::response(
        200,
        "",
        &body.to_string(),
    )])
    .await;
    let agents = json!({"bot": {"role": "worker", "public_key": public, "expires_at": 0}});
    let (dir, root) = device(&api.server, agents);
    std::fs::create_dir_all(root.join("creds")).unwrap();
    std::fs::write(local::creds_path(&root, "bot"), pending(&seed)).unwrap();
    let mut state = local::load(&root).unwrap();
    let result = refresh(&root, &mut state, "bot").await;
    (result, seed, root, dir)
}

#[tokio::test]
async fn refresh_writes_the_issued_jwt_beside_the_same_seed() {
    let mut issued = String::new();
    let (result, seed, root, _dir) = refresh_with(|public| {
        issued = jwt(json!({"sub": public, "name": "bot", "exp": 1, "iat": 0}));
        issued.clone()
    })
    .await;
    result.unwrap();
    let text = std::fs::read_to_string(local::creds_path(&root, "bot")).unwrap();
    assert_eq!(text, pending(&seed).replace("PENDING", &issued));
    assert!(local::load(&root).unwrap().agents["bot"].expires_at > local::now());
}

#[tokio::test]
async fn refresh_refuses_a_jwt_that_would_add_a_seed_block() {
    // Regression: the JWT was stored verbatim, so a newline in it could add
    // a second seed block, which seed() and NATS clients read first.
    let other = nkeys::KeyPair::new_user().seed().unwrap();
    let (result, seed, root, _dir) = refresh_with(|public| {
        format!(
            "{}\n------END NATS USER JWT------\n\n-----BEGIN USER NKEY SEED-----\n\
             {other}\n------END USER NKEY SEED------",
            jwt(json!({"sub": public, "name": "bot"}))
        )
    })
    .await;
    assert!(result.is_err(), "a JWT carrying a second seed was stored");
    assert_eq!(local::seed(&root, "bot").unwrap(), seed);
}

#[tokio::test]
async fn refresh_refuses_a_jwt_issued_to_another_identity() {
    // The hub binds an identity to its JWT's `name` claim.
    let (result, seed, root, _dir) =
        refresh_with(|public| jwt(json!({"sub": public, "name": "mallory"}))).await;
    let err = result.unwrap_err().to_string();
    assert!(err.contains("identity mismatch"), "{err}");
    let text = std::fs::read_to_string(local::creds_path(&root, "bot")).unwrap();
    assert_eq!(text, pending(&seed));
}
