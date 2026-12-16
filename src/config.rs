use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_API_BASE: &str = "https://index-translate.bilibili.com/v1";
pub const DEFAULT_MODEL: &str = "Index-Translate-35B-A3B";
pub const DEFAULT_PORT: u16 = 8080;
pub const MAX_MODELS: [&str; 3] = [
    "Index-Translate-35B-A3B",
    "Index-Translate-9B",
    "Index-Translate-2B",
];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub host: String,
    pub port: u16,
    pub model: String,
    pub api_base: String,
    pub upstream_proxy: Option<String>,
    pub max_inflight: usize,
    pub max_connections: usize,
    pub max_request_bytes: usize,
    pub max_response_bytes: usize,
    pub upstream_timeout_secs: u64,
    pub stream_idle_timeout_secs: u64,
    pub log_file: Option<PathBuf>,
    #[serde(skip)]
    pub config_file: Option<PathBuf>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_owned(),
            port: DEFAULT_PORT,
            model: DEFAULT_MODEL.to_owned(),
            api_base: DEFAULT_API_BASE.to_owned(),
            upstream_proxy: None,
            max_inflight: 128,
            max_connections: 256,
            max_request_bytes: 16 * 1024 * 1024,
            max_response_bytes: 32 * 1024 * 1024,
            upstream_timeout_secs: 180,
            stream_idle_timeout_secs: 45,
            log_file: None,
            config_file: None,
        }
    }
}

impl AppConfig {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let Some(path) = path.map(Path::to_path_buf).or_else(default_config_path) else {
            return Ok(Self::default());
        };
        match std::fs::read_to_string(&path) {
            Ok(contents) => {
                let mut config: Self = toml::from_str(&contents)
                    .with_context(|| format!("invalid configuration file {}", path.display()))?;
                config.config_file = Some(path);
                Ok(config)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                config_file: Some(path),
                ..Self::default()
            }),
            Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
        }
    }

    pub fn apply_cli(&mut self, cli: &crate::Cli) {
        if let Some(host) = &cli.host {
            self.host = host.clone();
        }
        if let Some(port) = cli.port {
            self.port = port;
        }
        if let Some(model) = &cli.model {
            self.model = model.clone();
        }
        if let Some(api_base) = &cli.api_base {
            self.api_base = api_base.clone();
        }
        if cli.upstream_proxy.is_some() {
            self.upstream_proxy = cli.upstream_proxy.clone();
        }
        if let Some(max_inflight) = cli.max_inflight {
            self.max_inflight = max_inflight.max(1);
        }
        if let Some(max_request_bytes) = cli.max_request_bytes {
            self.max_request_bytes = max_request_bytes.max(1024);
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.api_base.trim().is_empty() {
            anyhow::bail!("--api-base cannot be empty");
        }
        if self.max_inflight == 0 {
            anyhow::bail!("max_inflight must be greater than zero");
        }
        if self.max_connections == 0 {
            anyhow::bail!("max_connections must be greater than zero");
        }
        if self.max_request_bytes < 1024 {
            anyhow::bail!("max_request_bytes must be at least 1024");
        }
        if self.max_response_bytes < 1024 {
            anyhow::bail!("max_response_bytes must be at least 1024");
        }
        Ok(())
    }

    pub fn config_path(&self) -> Option<PathBuf> {
        self.config_file.clone().or_else(default_config_path)
    }

    pub fn pid_file_path(&self) -> Option<PathBuf> {
        self.config_path()
            .map(|path| path.with_file_name("index-translate-proxy.pid"))
    }

    pub fn save_default(&self) -> Result<PathBuf> {
        let path = self
            .config_path()
            .context("could not determine config directory")?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self)?;
        std::fs::write(&path, body)
            .with_context(|| format!("could not write {}", path.display()))?;
        Ok(path)
    }
}

fn default_config_path() -> Option<PathBuf> {
    if let Some(value) = std::env::var_os("INDEX_TRANSLATE_CONFIG") {
        return Some(PathBuf::from(value));
    }
    ProjectDirs::from("", "Bilibili", "IndexTranslateProxy")
        .map(|dirs| dirs.config_dir().join("config.toml"))
}
