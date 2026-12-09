//! Read-only client for the Cudy mesh root's LuCI web UI (verified on AP3600 firmware
//! 2.5.26). Only these requests are ever sent:
//!
//! 1. `GET  {url}/cgi-bin/luci` — login page (HTTP 403) with hidden `_csrf`, `token`, `salt`;
//! 2. `POST {url}/cgi-bin/luci/admin/get_token` (empty body) — the token as plain text;
//! 3. `POST {url}/cgi-bin/luci/` — the login form; success sets the `sysauth` cookie;
//! 4. `GET  {url}/cgi-bin/luci/admin/network/mesh/clients` — mesh node JSON.
//!
//! The web UI answers 403 to requests without a browser User-Agent, so every request
//! carries one. It also redirects (307) any request whose `Host` is neither its own IP nor
//! `cudyap.net`, so with a DNS-name url every request carries `Host: cudyap.net`.

use crate::config::{MeshConfig, MeshNodeConfig};
use crate::mesh::{check_complete, excerpt, parse_clients, NodeReport};
use anyhow::{anyhow, Context, Result};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120 Safari/537.36";

/// The only host name the antenna firmware accepts for itself.
const ANTENNA_HOST: &str = "cudyap.net";

/// Upper bound for one HTTP request to the antenna (LAN; normally milliseconds).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Value of the `<input ... name="NAME" ... value="...">` tag in `html`, attribute order and
/// quote style free. `None` when there is no such input.
pub fn hidden_input(html: &str, name: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let mut from = 0;
    while let Some(pos) = lower[from..].find("<input") {
        let start = from + pos;
        let end = lower[start..].find('>').map_or(html.len(), |e| start + e);
        let tag = &html[start..end];
        if attr_value(tag, "name").as_deref() == Some(name) {
            return Some(attr_value(tag, "value").unwrap_or_default());
        }
        from = end;
    }
    None
}

/// `attr="v"` / `attr='v'` inside one tag (case-insensitive attribute name, whole word).
fn attr_value(tag: &str, attr: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(pos) = lower[from..].find(attr) {
        let at = from + pos;
        from = at + attr.len();
        let before_ok = at == 0 || lower.as_bytes()[at - 1].is_ascii_whitespace();
        let rest = lower[from..].trim_start();
        if !before_ok || !rest.starts_with('=') {
            continue;
        }
        let vstart = tag.len() - rest.len() + 1;
        let v = tag[vstart..].trim_start();
        let quote = v.chars().next()?;
        if quote == '"' || quote == '\'' {
            let inner = &v[1..];
            return inner.find(quote).map(|e| inner[..e].to_string());
        }
        let e = v
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(v.len());
        return Some(v[..e].to_string());
    }
    None
}

/// Login password digest of `sysauth.js`: `sha256hex(sha256hex(password + salt) + token)`.
pub fn password_hash(password: &str, salt: &str, token: &str) -> String {
    let h = hex::encode(Sha256::digest(format!("{}{}", password, salt)));
    hex::encode(Sha256::digest(format!("{}{}", h, token)))
}

/// The login form hidden fields from the login page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginForm {
    pub csrf: String,
    pub token: String,
    pub salt: String,
}

pub fn parse_login_form(html: &str) -> Result<LoginForm> {
    let salt = hidden_input(html, "salt")
        .ok_or_else(|| anyhow!("login page has no salt input: {}", excerpt(html)))?;
    Ok(LoginForm {
        csrf: hidden_input(html, "_csrf").unwrap_or_default(),
        token: hidden_input(html, "token").unwrap_or_default(),
        salt,
    })
}

/// A clients page that is really the login page (session expired) or a refusal.
fn looks_like_login(body: &str) -> bool {
    let t = body.trim_start();
    t.starts_with('<') || body.contains("luci_password")
}

enum ClientsReply {
    Body(String),
    NeedsLogin(String),
}

pub struct CudyClient {
    http: reqwest::Client,
    base: String,
    username: String,
    password: String,
    nodes: Vec<MeshNodeConfig>,
    logged_in: AtomicBool,
}

impl CudyClient {
    pub fn new(cfg: &MeshConfig) -> Result<Self> {
        let url = reqwest::Url::parse(&cfg.url).context("parse mesh url")?;
        let mut headers = reqwest::header::HeaderMap::new();
        // `Url::domain()` is `None` for an IP address, which the antenna accepts as is.
        if url.domain().is_some() {
            headers.insert(
                reqwest::header::HOST,
                reqwest::header::HeaderValue::from_static(ANTENNA_HOST),
            );
        }
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .user_agent(BROWSER_USER_AGENT)
            .cookie_store(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("build mesh HTTP client")?;
        Ok(Self {
            http,
            base: cfg.url.trim_end_matches('/').to_string(),
            username: cfg.username.clone(),
            password: cfg.password.clone(),
            nodes: cfg.nodes.clone(),
            logged_in: AtomicBool::new(false),
        })
    }

    pub fn url(&self) -> &str {
        &self.base
    }

    /// Mesh node reports; logs in first when needed and once more when the session expired.
    pub async fn fetch_clients(&self) -> Result<Vec<NodeReport>> {
        // The session counts as good again only after an understood answer: any failure
        // (also a cancelled check) makes the next check log in afresh.
        let fresh = !self.logged_in.swap(false, Ordering::Relaxed);
        if fresh {
            self.login().await?;
        }
        let body = match self.get_clients().await? {
            ClientsReply::Body(b) => b,
            ClientsReply::NeedsLogin(why) if fresh => {
                return Err(anyhow!("mesh clients refused right after login: {}", why));
            }
            ClientsReply::NeedsLogin(why) => {
                tracing::info!(url = %self.base, reason = %why, "mesh session expired; logging in again");
                self.login().await?;
                match self.get_clients().await? {
                    ClientsReply::Body(b) => b,
                    ClientsReply::NeedsLogin(why) => {
                        return Err(anyhow!("mesh clients refused after re-login: {}", why));
                    }
                }
            }
        };
        tracing::debug!(url = %self.base, body = %body, "mesh clients raw body");
        let reports = parse_clients(&body)
            .and_then(|r| check_complete(&self.nodes, &r).map(|()| r))
            .map_err(|e| {
                tracing::warn!(url = %self.base, error = %e, "mesh clients answer not usable");
                anyhow!(e)
            })?;
        self.logged_in.store(true, Ordering::Relaxed);
        Ok(reports)
    }

    async fn get_clients(&self) -> Result<ClientsReply> {
        let url = format!("{}/cgi-bin/luci/admin/network/mesh/clients", self.base);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .with_context(|| format!("GET {}", url))?;
        let status = resp.status();
        if status.is_redirection() || status.as_u16() == 401 || status.as_u16() == 403 {
            return Ok(ClientsReply::NeedsLogin(format!("HTTP {}", status)));
        }
        let body = resp.text().await.with_context(|| format!("read {}", url))?;
        if !status.is_success() {
            return Err(anyhow!("GET {}: HTTP {}: {}", url, status, excerpt(&body)));
        }
        if looks_like_login(&body) {
            return Ok(ClientsReply::NeedsLogin(format!(
                "HTML instead of JSON: {}",
                excerpt(&body)
            )));
        }
        Ok(ClientsReply::Body(body))
    }

    async fn login(&self) -> Result<()> {
        let page_url = format!("{}/cgi-bin/luci", self.base);
        let page = self
            .http
            .get(&page_url)
            .send()
            .await
            .with_context(|| format!("GET {}", page_url))?;
        let page_status = page.status();
        let html = page
            .text()
            .await
            .with_context(|| format!("read {}", page_url))?;
        let form = parse_login_form(&html)
            .with_context(|| format!("GET {}: HTTP {}", page_url, page_status))?;

        let token_url = format!("{}/cgi-bin/luci/admin/get_token", self.base);
        let resp = self
            .http
            .post(&token_url)
            .send()
            .await
            .with_context(|| format!("POST {}", token_url))?;
        let token_status = resp.status();
        let raw = resp
            .text()
            .await
            .with_context(|| format!("read {}", token_url))?;
        if !token_status.is_success() {
            return Err(anyhow!(
                "POST {}: HTTP {}: {}",
                token_url,
                token_status,
                excerpt(&raw)
            ));
        }
        let token = match raw.trim().trim_matches('"') {
            "" => form.token.clone(),
            t => t.to_string(),
        };
        if token.is_empty() {
            return Err(anyhow!("POST {}: empty token", token_url));
        }

        let hash = password_hash(&self.password, &form.salt, &token);
        let timeclock = chrono::Utc::now().timestamp().to_string();
        let login_url = format!("{}/cgi-bin/luci/", self.base);
        let resp = self
            .http
            .post(&login_url)
            .form(&[
                ("luci_username", self.username.as_str()),
                ("luci_password", hash.as_str()),
                ("salt", form.salt.as_str()),
                ("token", token.as_str()),
                ("_csrf", form.csrf.as_str()),
                ("zonename", ""),
                ("timeclock", timeclock.as_str()),
            ])
            .send()
            .await
            .with_context(|| format!("POST {}", login_url))?;
        let status = resp.status();
        let got_session = resp
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .any(|v| {
                v.to_str()
                    .is_ok_and(|s| s.trim_start().starts_with("sysauth"))
            });
        if !(status.is_success() || status.is_redirection()) || !got_session {
            return Err(anyhow!(
                "mesh login rejected: HTTP {}, sysauth cookie {}",
                status,
                if got_session { "set" } else { "not set" }
            ));
        }
        tracing::info!(url = %self.base, user = %self.username, "mesh login ok");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<html><body><form method="post">
<input type="hidden" name="_csrf" value="csrf-123">
<input type="hidden" name="token" class="form-control" value="page-token">
<input type="hidden" name="salt" class="form-control" value="s4lt">
<input type="password" name="luci_password" class="form-control">
</form></body></html>"#;

    #[test]
    fn login_form_hidden_inputs_parsed() {
        let f = parse_login_form(PAGE).unwrap();
        assert_eq!(
            f,
            LoginForm {
                csrf: "csrf-123".into(),
                token: "page-token".into(),
                salt: "s4lt".into()
            }
        );
    }

    #[test]
    fn hidden_input_attribute_order_and_quotes() {
        let html = r#"<INPUT value='v1' type=hidden NAME='salt'/><input name=token value=t2>"#;
        assert_eq!(hidden_input(html, "salt").as_deref(), Some("v1"));
        assert_eq!(hidden_input(html, "token").as_deref(), Some("t2"));
        assert_eq!(hidden_input(html, "_csrf"), None);
        // `data-name="salt"` is not `name="salt"`.
        assert_eq!(
            hidden_input(r#"<input data-name="salt" value="x">"#, "salt"),
            None
        );
    }

    #[test]
    fn login_page_without_salt_is_an_error() {
        let err = parse_login_form("<html>nope</html>")
            .unwrap_err()
            .to_string();
        assert!(err.contains("no salt"), "{}", err);
    }

    #[test]
    fn password_hash_is_double_sha256_hex() {
        // Expected values computed independently with Python hashlib.
        assert_eq!(
            password_hash("pw", "salt", "token"),
            "4e926caede6a6626fe9c33796b345472d32e6dab8c46f6066a52878f57541760"
        );
        assert_eq!(
            password_hash("secret", "S4LT", "tok123"),
            "eb84d45223444c77f085f9435a7784209806a7a9a24fd0dfa75cbc163cdeff1e"
        );
    }

    #[test]
    fn login_html_detected() {
        assert!(looks_like_login("  <!DOCTYPE html><html>"));
        assert!(looks_like_login(r#"{"x": "luci_password"}"#));
        assert!(!looks_like_login(r#"[{"id":"1"}]"#));
    }
}
