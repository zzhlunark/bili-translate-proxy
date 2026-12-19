use anyhow::{Context, Result};
use clap::ValueEnum;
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

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
#[value(rename_all = "kebab-case")]
pub enum ProxyMode {
    #[default]
    DirectFirst,
    ProxyOnly,
    DirectOnly,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub host: String,
    pub port: u16,
    pub model: String,
    pub api_base: String,
    pub upstream_proxy: Option<String>,
    pub proxy_mode: ProxyMode,
    pub max_inflight: usize,
    pub max_connections: usize,
    pub max_aggregate_requests: usize,
    pub max_request_bytes: usize,
    pub max_response_bytes: usize,
    pub max_buffer_memory_bytes: usize,
    pub upstream_timeout_secs: u64,
    pub stream_idle_timeout_secs: u64,
    pub autostart_silent: bool,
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
            proxy_mode: ProxyMode::DirectFirst,
            max_inflight: 128,
            max_connections: 256,
            max_aggregate_requests: 4,
            max_request_bytes: 16 * 1024 * 1024,
            max_response_bytes: 32 * 1024 * 1024,
            max_buffer_memory_bytes: 192 * 1024 * 1024,
            upstream_timeout_secs: 180,
            stream_idle_timeout_secs: 45,
            autostart_silent: true,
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
        if let Some(proxy_mode) = cli.proxy_mode {
            self.proxy_mode = proxy_mode;
        }
        if let Some(max_inflight) = cli.max_inflight {
            self.max_inflight = max_inflight.max(1);
        }
        if let Some(max_request_bytes) = cli.max_request_bytes {
            self.max_request_bytes = max_request_bytes.max(1024);
        }
        if let Some(max_aggregate_requests) = cli.max_aggregate_requests {
            self.max_aggregate_requests = max_aggregate_requests.max(1);
        }
        if let Some(max_buffer_memory_bytes) = cli.max_buffer_memory_bytes {
            self.max_buffer_memory_bytes = max_buffer_memory_bytes.max(1024);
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
        if self.max_aggregate_requests == 0 {
            anyhow::bail!("max_aggregate_requests must be greater than zero");
        }
        if self.max_request_bytes < 1024 {
            anyhow::bail!("max_request_bytes must be at least 1024");
        }
        if self.max_response_bytes < 1024 {
            anyhow::bail!("max_response_bytes must be at least 1024");
        }
        if self.max_buffer_memory_bytes < 1024 {
            anyhow::bail!("max_buffer_memory_bytes must be at least 1024");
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
        let temporary_path = path.with_extension(format!(
            "toml.{}.{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let write_result = (|| -> Result<()> {
            use std::io::Write;
            let mut file = create_private_file(&temporary_path)?;
            file.write_all(body.as_bytes())
                .with_context(|| format!("could not write {}", temporary_path.display()))?;
            file.sync_all()
                .with_context(|| format!("could not flush {}", temporary_path.display()))?;
            replace_file(&temporary_path, &path)?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = std::fs::remove_file(&temporary_path);
        }
        write_result?;
        Ok(path)
    }
}

#[cfg(not(windows))]
fn create_private_file(path: &Path) -> Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .with_context(|| format!("could not create {}", path.display()))
}

#[cfg(windows)]
fn current_user_sid() -> Result<String> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(std::io::Error::last_os_error()).context("could not identify current user");
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut required = 0;
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &mut required,
        );
    }
    if required < std::mem::size_of::<TOKEN_USER>() as u32 {
        return Err(std::io::Error::last_os_error())
            .context("could not query current user identity");
    }
    let mut buffer = vec![0usize; (required as usize).div_ceil(std::mem::size_of::<usize>())];
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            required,
            &mut required,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error())
            .context("could not read current user identity");
    }
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut sid_text = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid_text) } == 0 {
        return Err(std::io::Error::last_os_error())
            .context("could not format current user identity");
    }
    let mut length = 0;
    unsafe {
        while *sid_text.add(length) != 0 {
            length += 1;
        }
    }
    let sid = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(sid_text, length) });
    unsafe {
        LocalFree(sid_text.cast());
    }
    Ok(sid)
}

#[cfg(windows)]
fn create_private_file(path: &Path) -> Result<std::fs::File> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{LocalFree, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ,
    };

    // A protected DACL prevents credentials from inheriting access granted to other users.
    let sddl = format!("D:P(A;;FA;;;{})(A;;FA;;;SY)", current_user_sid()?)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut descriptor = std::ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error())
            .context("could not build private configuration permissions");
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let path_wide = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let handle = unsafe {
        CreateFileW(
            path_wide.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    let error = std::io::Error::last_os_error();
    unsafe {
        LocalFree(descriptor);
    }
    if handle == INVALID_HANDLE_VALUE {
        return Err(error)
            .with_context(|| format!("could not create private configuration {}", path.display()));
    }
    Ok(unsafe { std::fs::File::from_raw_handle(handle) })
}

#[cfg(not(windows))]
fn replace_file(source: &Path, destination: &Path) -> Result<()> {
    std::fs::rename(source, destination)
        .with_context(|| format!("could not replace {}", destination.display()))
}

#[cfg(windows)]
fn replace_file(source: &Path, destination: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let source_wide = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let destination_wide = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let result = unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileExW(
            source_wide.as_ptr(),
            destination_wide.as_ptr(),
            windows_sys::Win32::Storage::FileSystem::MOVEFILE_REPLACE_EXISTING
                | windows_sys::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("could not replace {}", destination.display()));
    }
    Ok(())
}

fn default_config_path() -> Option<PathBuf> {
    if let Some(value) = std::env::var_os("INDEX_TRANSLATE_CONFIG") {
        return Some(PathBuf::from(value));
    }
    ProjectDirs::from("", "Bilibili", "IndexTranslateProxy")
        .map(|dirs| dirs.config_dir().join("config.toml"))
}

#[cfg(test)]
mod tests {
    use super::{AppConfig, ProxyMode};
    use std::path::PathBuf;

    fn temporary_config_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "index-translate-proxy-config-{}-{}.toml",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ))
    }

    #[test]
    fn existing_config_files_receive_compatible_defaults() {
        let config: AppConfig =
            toml::from_str("host = '127.0.0.1'\nport = 8080\nmax_inflight = 128\n").unwrap();

        assert_eq!(config.proxy_mode, ProxyMode::DirectFirst);
        assert_eq!(config.max_aggregate_requests, 4);
        assert_eq!(config.max_buffer_memory_bytes, 192 * 1024 * 1024);
    }

    #[test]
    fn saved_config_replaces_existing_file() {
        let config_path = temporary_config_path();
        let mut config = AppConfig {
            config_file: Some(config_path.clone()),
            upstream_proxy: Some("http://127.0.0.1:7890".to_owned()),
            ..AppConfig::default()
        };
        config.save_default().unwrap();
        config.port = 43210;
        config.save_default().unwrap();

        let saved = AppConfig::load(Some(&config_path)).unwrap();
        assert_eq!(saved.port, 43210);
        assert_eq!(saved.upstream_proxy, config.upstream_proxy);
        std::fs::remove_file(config_path).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn saved_config_has_protected_current_user_and_system_dacl() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
            SDDL_REVISION_1, SE_FILE_OBJECT,
        };
        use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;

        let config_path = temporary_config_path();
        let config = AppConfig {
            config_file: Some(config_path.clone()),
            ..AppConfig::default()
        };
        config.save_default().unwrap();
        config.save_default().unwrap();
        let path_wide = config_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>();
        let mut descriptor = std::ptr::null_mut();
        let error = unsafe {
            GetNamedSecurityInfoW(
                path_wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        assert_eq!(error, 0);
        let mut dacl_text = std::ptr::null_mut();
        let converted = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut dacl_text,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(converted, 0);
        let mut length = 0;
        unsafe {
            while *dacl_text.add(length) != 0 {
                length += 1;
            }
        }
        let dacl =
            String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(dacl_text, length) });
        unsafe {
            LocalFree(dacl_text.cast());
            LocalFree(descriptor);
        }
        assert!(dacl.starts_with("D:P("));
        assert!(dacl.contains(&format!("(A;;FA;;;{})", super::current_user_sid().unwrap())));
        assert!(dacl.contains("(A;;FA;;;SY)"));
        assert_eq!(dacl.matches("(A;;FA;;;").count(), 2);
        assert!(!dacl.contains(";;;WD)"));
        assert!(!dacl.contains(";;;BU)"));
        std::fs::remove_file(config_path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn saved_config_has_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let config_path = temporary_config_path();
        let config = AppConfig {
            config_file: Some(config_path.clone()),
            ..AppConfig::default()
        };

        config.save_default().unwrap();
        let permissions = std::fs::metadata(&config_path).unwrap().permissions();
        assert_eq!(permissions.mode() & 0o777, 0o600);
        let _ = std::fs::remove_file(config_path);
    }
}
