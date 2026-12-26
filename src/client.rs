//! HTTP client for the daemon's API, behind the CLI's client subcommands.

use anyhow::{Context, Result};
use reqwest::{Method, RequestBuilder, Response, StatusCode, Url};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

fn is_loopback_host(url: &Url) -> bool {
    match url.host_str() {
        Some("localhost") => true,
        Some(h) => h
            .trim_matches(|c| c == '[' || c == ']')
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
        None => false,
    }
}

/// The API token from `--api-token`, else from the token file. `None` when neither is set.
///
/// An empty token is an error: a daemon started with one answers 401 to everyone.
pub fn resolve_api_token(token: Option<String>, token_file: Option<&Path>) -> Result<Option<String>> {
    let (token, source) = match (token, token_file) {
        (Some(tok), _) => (tok, "the API token".to_string()),
        (None, Some(path)) => (
            std::fs::read_to_string(path)
                .with_context(|| format!("failed to read API token file {}", path.display()))?,
            format!("API token file {}", path.display()),
        ),
        (None, None) => return Ok(None),
    };
    let token = token.trim();
    anyhow::ensure!(!token.is_empty(), "{source} is empty");
    Ok(Some(token.to_string()))
}

pub struct ApiClient {
    http: reqwest::Client,
    base: String,
    token: Option<String>,
}

impl ApiClient {
    pub fn new(base_url: &str, token: Option<String>) -> Result<Self> {
        let parsed = Url::parse(base_url)
            .with_context(|| format!("invalid CR_STEWARD_URL: {base_url}"))?;
        if token.is_some() {
            match parsed.scheme() {
                "https" => {}
                "http" if is_loopback_host(&parsed) => {}
                scheme => anyhow::bail!(
                    "refusing non-HTTPS URL ({scheme}://{}) when an API token is configured; HTTP is allowed only for loopback hosts",
                    parsed.host_str().unwrap_or("")
                ),
            }
        }
        let http = reqwest::Client::builder()
            .user_agent(concat!("cr-steward/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            http,
            base: base_url.trim_end_matches('/').to_string(),
            token,
        })
    }

    /// `GET <base><path>` with URL-encoded query parameters, decoded from JSON.
    pub async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        let req = self.request(Method::GET, path).query(query);
        Ok(self.send(req).await?.json().await?)
    }

    pub async fn post<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B) -> Result<T> {
        let req = self.request(Method::POST, path).json(body);
        Ok(self.send(req).await?.json().await?)
    }

    /// `PATCH` for endpoints that answer `204 No Content`.
    pub async fn patch<B: Serialize>(&self, path: &str, body: &B) -> Result<()> {
        let req = self.request(Method::PATCH, path).json(body);
        let resp = self.send(req).await?;
        let status = resp.status();
        if status != StatusCode::NO_CONTENT {
            let url = resp.url().to_string();
            anyhow::bail!("{url}: expected 204 No Content, got {status}");
        }
        Ok(())
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let req = self.http.request(method, format!("{}{path}", self.base));
        match &self.token {
            Some(tok) => req.bearer_auth(tok),
            None => req,
        }
    }

    /// Send, turning a non-2xx answer into an error that carries the server's message.
    async fn send(&self, req: RequestBuilder) -> Result<Response> {
        let resp = req.send().await?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let url = resp.url().to_string();
        let body: String = resp.text().await.unwrap_or_default().chars().take(500).collect();
        anyhow::bail!("{url}: {status}: {}", body.trim())
    }
}
