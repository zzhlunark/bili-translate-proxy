use crate::config::{AppConfig, ProxyMode};
use anyhow::{Context, Result};
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE, RETRY_AFTER, USER_AGENT};
use reqwest::{Client, Proxy, Response, StatusCode};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tracing::{debug, warn};

#[derive(Clone)]
struct ClientSet {
    fingerprint: String,
    direct: Client,
    fallback: Option<Client>,
}

#[derive(Clone)]
pub struct Upstream {
    config: Arc<AppConfig>,
    clients: Arc<RwLock<ClientSet>>,
}

impl Upstream {
    pub fn new(config: Arc<AppConfig>) -> Result<Self> {
        config.validate()?;
        let clients = build_clients(&config)?;
        Ok(Self {
            config,
            clients: Arc::new(RwLock::new(clients)),
        })
    }

    fn client_set(&self) -> Result<ClientSet> {
        let fingerprint = proxy_fingerprint(self.config.upstream_proxy.as_deref());
        if let Some(cached) = self
            .clients
            .read()
            .ok()
            .filter(|set| set.fingerprint == fingerprint)
        {
            return Ok(cached.clone());
        }
        let clients = build_clients(&self.config)?;
        *self
            .clients
            .write()
            .map_err(|_| anyhow::anyhow!("upstream client lock poisoned"))? = clients.clone();
        Ok(clients)
    }

    pub async fn post_json(&self, route: &str, query: &str, body: Value) -> Result<Response> {
        let clients = self.client_set()?;
        let url = format!(
            "{}{}{}",
            self.config.api_base.trim_end_matches('/'),
            route,
            query
        );
        let mut last_error = None;

        for attempt in 0..4 {
            let paths = match self.config.proxy_mode {
                ProxyMode::DirectFirst => {
                    let mut paths = vec![(&clients.direct, "direct")];
                    if let Some(fallback) = &clients.fallback {
                        paths.push((fallback, "proxy"));
                    }
                    paths
                }
                ProxyMode::ProxyOnly => clients
                    .fallback
                    .as_ref()
                    .map(|client| vec![(client, "proxy")])
                    .unwrap_or_default(),
                ProxyMode::DirectOnly => vec![(&clients.direct, "direct")],
            };
            if paths.is_empty() {
                anyhow::bail!("proxy-mode=proxy-only has no configured proxy egress");
            }

            for (client, label) in &paths {
                let mut headers = HeaderMap::new();
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                headers.insert(
                    USER_AGENT,
                    HeaderValue::from_static("Index-Translate-Proxy/2.0"),
                );
                let result = client.post(&url).headers(headers).json(&body).send().await;
                match result {
                    Ok(response) if is_retryable_status(response.status()) => {
                        let status = response.status();
                        let retry_after = response
                            .headers()
                            .get(RETRY_AFTER)
                            .and_then(|value| value.to_str().ok())
                            .and_then(|value| value.parse::<u64>().ok())
                            .map(Duration::from_secs);
                        debug!(
                            egress = *label,
                            code = status.as_u16(),
                            attempt,
                            "upstream returned retryable status"
                        );
                        last_error = Some(UpstreamFailure::Status(status, response, retry_after));
                    }
                    Ok(response)
                        if response.status().is_success()
                            || !should_fallback_status(response.status()) =>
                    {
                        return Ok(response);
                    }
                    Ok(response) => {
                        let status = response.status();
                        debug!(
                            egress = *label,
                            code = status.as_u16(),
                            "upstream request failed, trying another egress"
                        );
                        last_error = Some(UpstreamFailure::Status(status, response, None));
                    }
                    Err(error) => {
                        warn!(egress = *label, error = %error, attempt, "upstream request failed");
                        last_error = Some(UpstreamFailure::Transport(error.to_string()));
                    }
                }
            }

            if attempt < 3 && last_error.as_ref().is_some_and(UpstreamFailure::retryable) {
                let delay = last_error
                    .as_ref()
                    .and_then(UpstreamFailure::retry_after)
                    .unwrap_or_else(|| Duration::from_millis([300, 600, 1200][attempt]));
                tokio::time::sleep(delay).await;
                continue;
            }
            break;
        }

        match last_error {
            Some(UpstreamFailure::Status(_, response, _)) => Ok(response),
            Some(UpstreamFailure::Transport(message)) => Err(anyhow::anyhow!(message)),
            None => Err(anyhow::anyhow!("no upstream egress path is available")),
        }
    }

    pub fn response_limit(&self) -> usize {
        self.config.max_response_bytes
    }

    pub fn stream_idle_timeout(&self) -> Duration {
        Duration::from_secs(self.config.stream_idle_timeout_secs)
    }
}

enum UpstreamFailure {
    Status(StatusCode, Response, Option<Duration>),
    Transport(String),
}

impl UpstreamFailure {
    fn retryable(&self) -> bool {
        match self {
            Self::Status(status, _, _) => is_retryable_status(*status),
            Self::Transport(_) => true,
        }
    }

    fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Status(_, _, delay) => *delay,
            Self::Transport(_) => None,
        }
    }
}

fn build_clients(config: &AppConfig) -> Result<ClientSet> {
    let fingerprint = proxy_fingerprint(config.upstream_proxy.as_deref());
    let timeout = Duration::from_secs(config.upstream_timeout_secs);
    let direct = Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(8))
        .timeout(timeout)
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(16)
        .tcp_nodelay(true)
        .build()
        .context("could not build direct upstream client")?;

    let configured_proxy = config
        .upstream_proxy
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned);
    let forced_proxy =
        if config.proxy_mode == ProxyMode::ProxyOnly {
            Some(configured_proxy.clone().or_else(|| environment_proxy_for(&config.api_base))
            .context("proxy-mode=proxy-only requires an upstream proxy applicable to the API URL")?)
        } else {
            None
        };
    let fallback = if config.proxy_mode == ProxyMode::DirectOnly {
        None
    } else if let Some(proxy) = forced_proxy.or(configured_proxy) {
        Some(
            Client::builder()
                .no_proxy()
                .proxy(Proxy::all(&proxy).with_context(|| {
                    format!("invalid upstream proxy URL: {}", redact_proxy(&proxy))
                })?)
                .connect_timeout(Duration::from_secs(15))
                .timeout(timeout)
                .pool_idle_timeout(Duration::from_secs(90))
                .pool_max_idle_per_host(16)
                .tcp_nodelay(true)
                .build()
                .context("could not build upstream proxy client")?,
        )
    } else if has_environment_proxy() {
        Some(
            Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .timeout(timeout)
                .pool_idle_timeout(Duration::from_secs(90))
                .pool_max_idle_per_host(16)
                .tcp_nodelay(true)
                .build()
                .context("could not build environment-proxy client")?,
        )
    } else {
        None
    };

    Ok(ClientSet {
        fingerprint,
        direct,
        fallback,
    })
}

fn has_environment_proxy() -> bool {
    [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .iter()
    .any(|name| std::env::var(name).is_ok_and(|value| !value.trim().is_empty()))
}

fn environment_proxy_for(api_base: &str) -> Option<String> {
    let url = reqwest::Url::parse(api_base).ok()?;
    environment_proxy_for_scheme(url.scheme(), |name| std::env::var(name).ok())
}

fn environment_proxy_for_scheme(
    scheme: &str,
    mut get: impl FnMut(&str) -> Option<String>,
) -> Option<String> {
    let names: &[&str] = match scheme {
        "https" => &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"],
        "http" => &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"],
        _ => return None,
    };
    names
        .iter()
        .find_map(|name| get(name).filter(|value| !value.trim().is_empty()))
}

#[cfg(test)]
mod tests {
    use super::environment_proxy_for_scheme;

    #[test]
    fn https_proxy_selection_ignores_http_only_proxy() {
        let get = |name: &str| match name {
            "HTTP_PROXY" => Some("http://http-only.example:8080".to_owned()),
            _ => None,
        };
        assert_eq!(environment_proxy_for_scheme("https", get), None);
        assert_eq!(
            environment_proxy_for_scheme("http", get),
            Some("http://http-only.example:8080".to_owned())
        );
    }
}

fn proxy_fingerprint(override_proxy: Option<&str>) -> String {
    let mut values = vec![override_proxy.unwrap_or("").to_owned()];
    for name in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ] {
        values.push(std::env::var(name).unwrap_or_default());
    }
    values.join("\0")
}

fn redact_proxy(proxy: &str) -> String {
    match reqwest::Url::parse(proxy) {
        Ok(mut url) if url.password().is_some() || url.username() != "" => {
            let _ = url.set_username("***");
            let _ = url.set_password(Some("***"));
            url.to_string()
        }
        _ => "<proxy URL>".to_owned(),
    }
}

fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::INTERNAL_SERVER_ERROR
        || status == StatusCode::BAD_GATEWAY
        || status == StatusCode::SERVICE_UNAVAILABLE
        || status == StatusCode::GATEWAY_TIMEOUT
}

fn should_fallback_status(status: StatusCode) -> bool {
    status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS || status.is_redirection()
}

pub async fn self_test(config: &AppConfig) -> Result<()> {
    self_test_with_output(config, true).await
}

pub async fn self_test_silent(config: &AppConfig) -> Result<()> {
    self_test_with_output(config, false).await
}

async fn self_test_with_output(config: &AppConfig, output: bool) -> Result<()> {
    if output {
        println!("Testing upstream reachability for {} ...", config.api_base);
    }
    let upstream = Upstream::new(Arc::new(config.clone()))?;
    let body = json!({
        "model": config.model,
        "messages": [{"role":"user","content":"请将以下文本翻译为英语：你好，世界。"}],
        "temperature": 0,
        "max_tokens": 64,
        "chat_template_kwargs": {"enable_thinking": false}
    });
    let response = upstream.post_json("/chat/completions", "", body).await?;
    let status = response.status();
    let bytes = response.bytes().await?;
    if !status.is_success() {
        anyhow::bail!(
            "upstream returned HTTP {}: {}",
            status,
            String::from_utf8_lossy(&bytes)
        );
    }
    let text = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|value| {
            value
                .pointer("/choices/0/message/content")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| String::from_utf8_lossy(&bytes).chars().take(120).collect());
    if output {
        println!("  OK -> {text}");
        println!("RESULT: PASS");
    }
    Ok(())
}

pub fn copy_response_headers(source: &HeaderMap, target: &mut HeaderMap) {
    for name in [CONTENT_TYPE, reqwest::header::CACHE_CONTROL, RETRY_AFTER] {
        if let Some(value) = source.get(&name) {
            target.insert(name, value.clone());
        }
    }
}
