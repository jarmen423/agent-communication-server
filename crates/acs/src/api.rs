//! HTTP device API. Never include response bodies, tokens or seeds in errors.
use crate::local::{self, State};
use anyhow::{bail, Context, Result};
use reqwest::{header::RETRY_AFTER, Client, Method, StatusCode, Url};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, SystemTime},
};
use tokio::time::Instant;

const REQUEST_BUDGET: Duration = Duration::from_secs(60);
const MAX_RETRIES: usize = 60;

fn retry_delay(header: &str) -> Option<Duration> {
    let delay = header
        .trim()
        .parse::<u64>()
        .map(Duration::from_secs)
        .ok()
        .or_else(|| {
            httpdate::parse_http_date(header)
                .ok()
                .map(|date| date.duration_since(SystemTime::now()).unwrap_or_default())
        })?;
    Some(delay.min(Duration::from_secs(10)))
}

pub struct Api {
    client: Client,
    pub server: String,
}

impl Api {
    pub fn new(server: &str) -> Result<Self> {
        let url = Url::parse(server).context("invalid control-plane URL")?;
        let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if (url.scheme() != "https" && !(url.scheme() == "http" && loopback))
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            bail!("control-plane URL requires HTTPS (HTTP allowed only on loopback) and no embedded credentials");
        }
        let mut client = Client::builder()
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none());
        // Plain HTTP goes only to loopback; a proxy from HTTP_PROXY/ALL_PROXY
        // would see the tokens in cleartext.
        if url.scheme() == "http" {
            client = client.no_proxy();
        }
        Ok(Self {
            server: server.trim_end_matches('/').to_owned(),
            client: client.build()?,
        })
    }

    /// The URL of `path`, which always starts with `/`.
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.server)
    }

    pub async fn request(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Value,
    ) -> Result<Value> {
        self.request_until(method, path, token, body, Instant::now() + REQUEST_BUDGET)
            .await
    }

    async fn request_until(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Value,
        deadline: Instant,
    ) -> Result<Value> {
        let builder = self.client.request(method, self.url(path));
        // RFC 8628 device requests use application/x-www-form-urlencoded.
        let mut req = if path == "/device/code" || path == "/device/token" {
            builder.form(&body)
        } else {
            builder.json(&body)
        };
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        let mut retries = 0;
        loop {
            let response = tokio::time::timeout_at(
                deadline,
                req.try_clone()
                    .context("cannot retry control-plane request")?
                    .send(),
            )
            .await
            .map_err(|_| anyhow::anyhow!("control-plane request timed out"))?
            .map_err(|_| anyhow::anyhow!("control plane unavailable"))?;
            let status = response.status();
            if status == StatusCode::SERVICE_UNAVAILABLE && retries < MAX_RETRIES {
                if let Some(delay) = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|h| h.to_str().ok())
                    .and_then(retry_delay)
                {
                    if Instant::now() + delay < deadline {
                        retries += 1;
                        drop(response);
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                }
            }
            let bytes = tokio::time::timeout_at(deadline, response.bytes())
                .await
                .map_err(|_| anyhow::anyhow!("control-plane request timed out"))?
                .context("cannot read control-plane response")?;
            if !status.is_success() {
                let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                // Error names are a fixed protocol vocabulary; don't reflect server text.
                let code = value["error"].as_str().unwrap_or("request_failed");
                let safe = match code {
                    "authorization_pending"
                    | "slow_down"
                    | "expired_token"
                    | "invalid_grant"
                    | "access_denied"
                    | "invalid_token"
                    | "identity_exists"
                    | "invalid_request"
                    | "invalid_client"
                    | "temporarily_unavailable"
                    | "rate_limited"
                    | "quota_exceeded"
                    | "key_in_use"
                    | "revocation_list_full"
                    | "unsupported_grant_type" => code,
                    _ => "request_failed",
                };
                bail!("HTTP {} {safe}", status.as_u16());
            }
            return serde_json::from_slice(&bytes).context("invalid control-plane response");
        }
    }
}

pub fn string(value: &Value, name: &str) -> Result<String> {
    value[name]
        .as_str()
        .map(str::to_owned)
        .with_context(|| format!("missing {name} in response"))
}

pub fn accept(root: &Path, state: &mut State, value: &Value) -> Result<()> {
    local::store_refresh(root, &string(value, "refresh_token")?)?;
    state.access_token = string(value, "access_token")?;
    state.access_expires_at = local::now().saturating_add(
        value["expires_in"]
            .as_u64()
            .context("missing token expiry")?,
    );
    if !root.join("device.json").exists()
        && root.join("state.json").exists()
        && root == crate::tenants::device_root(root)
    {
        return local::atomic_private(&root.join("state.json"), &serde_json::to_vec_pretty(state)?);
    }
    if root == crate::tenants::device_root(root) && root.join("device.json").exists() {
        let mut d = crate::tenants::device(root)?;
        d["access_token"] = json!(state.access_token);
        d["access_expires_at"] = json!(state.access_expires_at);
        local::atomic_private(&root.join("device.json"), &serde_json::to_vec_pretty(&d)?)?;
    } else {
        local::save(root, state)?;
    }
    crate::tenants::membership(root, value)
}

pub async fn authorized(root: &Path, state: &mut State) -> Result<Api> {
    let api = Api::new(&state.server)?;
    if state.access_expires_at <= local::now() + 30 {
        let value = api
            .request(
                Method::POST,
                "/device/token",
                None,
                json!({"grant_type": "refresh_token", "refresh_token": local::refresh(root)?}),
            )
            .await?;
        accept(root, state, &value)?;
    }
    Ok(api)
}

pub async fn login(
    root: &Path,
    server: &str,
    headless: bool,
    key: Option<String>,
    device_name: Option<String>,
) -> Result<()> {
    if root.join("device.json").exists() {
        bail!("already logged in; log out before changing devices");
    }
    let name = match device_name {
        Some(name) => name,
        None => match std::fs::read_to_string("/proc/sys/kernel/hostname") {
            Ok(name) => name,
            Err(_) => tokio::process::Command::new("/bin/hostname")
                .output()
                .await
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .unwrap_or_default(),
        },
    };
    let name = name
        .trim()
        .chars()
        .take(64)
        .collect::<String>()
        .trim()
        .to_owned();
    let mut code_body = json!({"client_id":"acs"});
    if !name.is_empty() && !name.chars().any(char::is_control) {
        code_body["device_name"] = json!(name);
    }
    let sent_name = key
        .is_none()
        .then(|| code_body["device_name"].as_str().map(str::to_owned))
        .flatten();
    let api = Api::new(server)?;
    let value = if let Some(key) = key {
        api.request(
            Method::POST,
            "/device/token",
            None,
            json!({"grant_type": "service_key", "key": key}),
        )
        .await?
    } else {
        let code = api
            .request(Method::POST, "/device/code", None, code_body)
            .await?;
        let url = string(&code, "verification_uri_complete")?;
        // Only open a URL belonging to the selected issuer.
        let verify = Url::parse(&url)?;
        if verify.origin() != Url::parse(&api.server)?.origin() {
            bail!("foreign verification URL refused");
        }
        // Whatever the server says: an hour at most, polled every 1–60 s.
        let lifetime = code["expires_in"].as_u64().unwrap_or(300).min(3_600);
        println!("Open {url}");
        println!(
            "and approve this device (the link expires in {} min)",
            lifetime.div_ceil(60)
        );
        use std::io::Write;
        std::io::stdout().flush()?;
        if !headless {
            let opener = if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            if tokio::process::Command::new(opener)
                .arg(&url)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await
                .is_err()
            {
                eprintln!("could not open browser; use the printed URL");
            }
        }
        let mut interval = code["interval"].as_u64().unwrap_or(5).clamp(1, 60);
        let deadline = local::now().saturating_add(lifetime);
        loop {
            if local::now() >= deadline {
                bail!("device login expired; run acs login again");
            }
            tokio::time::sleep(Duration::from_secs(interval)).await;
            match api.request(Method::POST, "/device/token", None,
                json!({"grant_type": "urn:ietf:params:oauth:grant-type:device_code", "device_code": code["device_code"], "client_id": "acs"})).await {
                Ok(value) => break value,
                Err(e) if e.to_string().ends_with("authorization_pending") => (),
                Err(e) if e.to_string().ends_with("slow_down") => interval += 5,
                Err(e) if e.to_string().ends_with("expired_token") => {
                    bail!("the sign-in link expired before it was approved; run acs login again")
                }
                Err(e) if e.to_string().ends_with("access_denied") => {
                    bail!("sign-in was denied in the browser; run acs login to try again")
                }
                Err(e) => return Err(e),
            }
        }
    };
    let mut state = State {
        server: api.server,
        tenant: string(&value, "tenant")?,
        device: string(&value, "device")?,
        device_name: sent_name,
        nats_url: string(&value, "nats_url")?,
        access_token: String::new(),
        access_expires_at: 0,
        agents: BTreeMap::new(),
    };
    crate::tenants::validate(&state.tenant)?;
    accept(root, &mut state, &value)?;
    let d = crate::tenants::device(root)?;
    let ts = d["tenants"].as_array().context("missing tenants")?;
    if let Some(t) = ts
        .iter()
        .find(|t| t["personal"] == true || t["kind"] == "personal")
        .or_else(|| (ts.len() == 1).then(|| &ts[0]))
    {
        local::atomic_private(&root.join("current"), string(t, "tenant")?.as_bytes())?;
    }
    println!("Logged in: tenant {} device {}", state.tenant, state.device);
    println!("Next: acs agent add <id> [--role worker], then acs up");
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
