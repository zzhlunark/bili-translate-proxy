use crate::config::AppConfig;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::time::sleep;

pub async fn setup(config: AppConfig) -> Result<()> {
    println!("Index-Translate Proxy setup");
    let config_path = config.save_default()?;
    println!("Configuration saved to {}", config_path.display());
    start_background(&config).await?;
    for _ in 0..20 {
        if health_check(&config).await {
            break;
        }
        sleep(Duration::from_millis(500)).await;
    }
    if !health_check(&config).await {
        anyhow::bail!("proxy did not become ready on port {}", config.port);
    }
    crate::upstream::self_test(&config).await?;
    println!("Local API: http://127.0.0.1:{}/v1", config.port);
    println!("Model: {}", config.model);
    println!("API Key: any string, for example index");
    print!("Enable start-on-login? [Y/n]: ");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if answer.trim().is_empty()
        || answer.trim().eq_ignore_ascii_case("y")
        || answer.trim().eq_ignore_ascii_case("yes")
    {
        install(config).await?;
    }
    Ok(())
}

pub async fn install(config: AppConfig) -> Result<()> {
    enable_autostart_with_output(&config, true).await
}

async fn enable_autostart_with_output(config: &AppConfig, output: bool) -> Result<()> {
    let mut config = config.clone();
    config.autostart_enabled = true;
    set_stored_autostart_preferences(&config, true)?;
    let path = config
        .config_path()
        .context("could not determine proxy configuration path")?;
    #[cfg(windows)]
    install_windows(&path, config.autostart_silent)?;
    #[cfg(target_os = "linux")]
    install_systemd(&config, &path)?;
    #[cfg(target_os = "macos")]
    install_launchd(&path, config.autostart_silent)?;
    if output {
        println!("Autostart installed with configuration {}", path.display());
    }
    start_background_with_output(&config, output).await
}

pub async fn enable_autostart(config: &AppConfig) -> Result<()> {
    enable_autostart_with_output(config, true).await
}

fn set_stored_autostart_preferences(config: &AppConfig, enabled: bool) -> Result<()> {
    let path = config
        .config_path()
        .context("could not determine proxy configuration path")?;
    let mut stored = AppConfig::load(Some(&path))?;
    stored.autostart_enabled = enabled;
    stored.autostart_silent = config.autostart_silent;
    stored.save_default()?;
    Ok(())
}

pub async fn autostart_silent(config: &AppConfig) -> Result<bool> {
    #[cfg(windows)]
    {
        return match windows_autostart_command()? {
            Some(command) => Ok(windows_startup_is_silent(&command)),
            None => Ok(config.autostart_silent),
        };
    }
    #[cfg(target_os = "linux")]
    {
        let Some(unit_path) = systemd_unit_path() else {
            return Ok(config.autostart_silent);
        };
        let unit = match std::fs::read_to_string(unit_path) {
            Ok(unit) => unit,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(config.autostart_silent)
            }
            Err(error) => return Err(error.into()),
        };
        Ok(unit
            .lines()
            .find_map(|line| {
                line.trim()
                    .strip_prefix("Environment=INDEX_TRANSLATE_AUTOSTART_SILENT=")
            })
            .map(|value| value == "1")
            .unwrap_or(config.autostart_silent))
    }
    #[cfg(target_os = "macos")]
    {
        let Some(plist_path) = launchd_plist_path() else {
            return Ok(config.autostart_silent);
        };
        let plist = match std::fs::read_to_string(plist_path) {
            Ok(plist) => plist,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(config.autostart_silent)
            }
            Err(error) => return Err(error.into()),
        };
        Ok(plist.contains("<key>ProcessType</key><string>Background</string>"))
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        Ok(config.autostart_silent)
    }
}

pub async fn set_autostart_silent(config: &AppConfig, silent: bool) -> Result<()> {
    let mut stored = AppConfig::load(config.config_path().as_deref())?;
    stored.autostart_silent = silent;
    stored.save_default()?;
    refresh_autostart(&stored)?;
    Ok(())
}

pub async fn toggle_autostart_silent(config: &AppConfig) -> Result<bool> {
    let silent = !autostart_silent(config).await?;
    set_autostart_silent(config, silent).await?;
    Ok(silent)
}

fn set_stored_autostart_enabled(config: &AppConfig, enabled: bool) -> Result<()> {
    let path = config
        .config_path()
        .context("could not determine proxy configuration path")?;
    let mut stored = AppConfig::load(Some(&path))?;
    stored.autostart_enabled = enabled;
    stored.save_default()?;
    Ok(())
}

pub async fn autostart_enabled(config: &AppConfig) -> Result<bool> {
    #[cfg(windows)]
    {
        let enabled = windows_autostart_command()?.is_some();
        if enabled != config.autostart_enabled {
            set_stored_autostart_enabled(config, enabled)?;
        }
        Ok(enabled)
    }
    #[cfg(target_os = "linux")]
    {
        let enabled = systemd_service_is_enabled()?;
        if enabled != config.autostart_enabled {
            set_stored_autostart_enabled(config, enabled)?;
        }
        Ok(enabled)
    }
    #[cfg(target_os = "macos")]
    {
        let enabled = launchd_service_is_loaded()
            .unwrap_or_else(|_| launchd_plist_path().is_some_and(|path| path.exists()));
        if enabled != config.autostart_enabled {
            set_stored_autostart_enabled(config, enabled)?;
        }
        Ok(enabled)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = config;
        Ok(false)
    }
}

pub async fn toggle_autostart_enabled(config: &AppConfig) -> Result<bool> {
    let enabled = !autostart_enabled(config).await?;
    if enabled {
        set_stored_autostart_preferences(config, true)?;
        enable_autostart_with_output(config, false).await?;
    } else {
        disable_and_stop_with_output(config, false).await?;
    }
    Ok(enabled)
}

pub async fn proxy_running(config: &AppConfig) -> bool {
    health_check(config).await
}

fn refresh_autostart(config: &AppConfig) -> Result<()> {
    #[cfg(windows)]
    if autostart_is_enabled()? {
        let config_path = config
            .config_path()
            .context("could not determine proxy configuration path")?;
        install_windows(&config_path, config.autostart_silent)?;
    }
    #[cfg(target_os = "linux")]
    if systemd_service_is_enabled()? {
        let config_path = config
            .config_path()
            .context("could not determine proxy configuration path")?;
        install_systemd(config, &config_path)?;
        run_service("systemctl", &["--user", "daemon-reload"])?;
    }
    #[cfg(target_os = "macos")]
    if launchd_plist_path().is_some_and(|path| path.exists()) {
        let config_path = config
            .config_path()
            .context("could not determine proxy configuration path")?;
        install_launchd(&config_path, config.autostart_silent)?;
    }
    Ok(())
}

async fn disable_and_stop_with_output(config: &AppConfig, output: bool) -> Result<()> {
    #[cfg(windows)]
    uninstall_windows()?;
    #[cfg(target_os = "linux")]
    if systemd_service_is_enabled()? {
        run_service(
            "systemctl",
            &[
                "--user",
                "disable",
                "--now",
                "index-translate-proxy.service",
            ],
        )?;
    }
    #[cfg(target_os = "macos")]
    if launchd_plist_path().is_some_and(|path| path.exists()) {
        uninstall_launchd()?;
    }
    stop_with_output(config, output).await?;
    set_stored_autostart_enabled(config, false)?;
    if output {
        println!("Autostart disabled and proxy stopped.");
    }
    Ok(())
}

pub async fn disable_and_stop(config: &AppConfig) -> Result<()> {
    disable_and_stop_with_output(config, true).await
}

pub async fn start_background(config: &AppConfig) -> Result<()> {
    start_background_with_output(config, true).await
}

pub async fn start_background_silent(config: &AppConfig) -> Result<()> {
    start_background_with_output(config, false).await
}

async fn start_background_with_output(config: &AppConfig, output: bool) -> Result<()> {
    if health_check(config).await {
        if output {
            println!("Proxy is already running on port {}.", config.port);
        }
        return Ok(());
    }
    let executable = std::env::current_exe().context("could not locate proxy executable")?;
    let config_path = config.save_default()?;
    #[cfg(windows)]
    let mut command = if let Some(launcher) = windows_launcher_path(&executable) {
        let mut command = Command::new("wscript.exe");
        command.arg(launcher).arg("--config").arg(&config_path);
        command
    } else {
        let mut command = Command::new(&executable);
        command.arg("serve").arg("--config").arg(&config_path);
        command
    };
    #[cfg(not(windows))]
    let mut command = Command::new(&executable);
    #[cfg(not(windows))]
    command.arg("serve").arg("--config").arg(&config_path);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.spawn().context("could not start the proxy")?;
    for _ in 0..20 {
        if health_check(config).await {
            return Ok(());
        }
        sleep(Duration::from_millis(250)).await;
    }
    anyhow::bail!("proxy process was launched but did not pass the health check")
}

pub async fn stop(config: &AppConfig) -> Result<()> {
    stop_with_output(config, true).await
}

pub async fn stop_silent(config: &AppConfig) -> Result<()> {
    stop_with_output(config, false).await
}

async fn stop_with_output(config: &AppConfig, output: bool) -> Result<()> {
    #[cfg(windows)]
    stop_windows(config).await?;
    #[cfg(target_os = "linux")]
    if systemd_service_is_enabled()? {
        run_service(
            "systemctl",
            &["--user", "stop", "index-translate-proxy.service"],
        )?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if health_check(config).await {
        stop_pid_file(config, output).await?;
    }
    #[cfg(target_os = "macos")]
    {
        if launchd_plist_path().is_some_and(|path| path.exists()) {
            stop_launchd()?;
        }
        if health_check(config).await {
            stop_pid_file(config, output).await?;
        }
    }
    if health_check(config).await {
        anyhow::bail!("proxy is still responding after stop")
    }
    if output {
        println!("Proxy stopped.");
    }
    Ok(())
}

pub async fn uninstall(config: &AppConfig) -> Result<()> {
    #[cfg(windows)]
    uninstall_windows()?;
    #[cfg(target_os = "linux")]
    if systemd_service_is_enabled()? || systemd_unit_path().is_some_and(|path| path.exists()) {
        run_service(
            "systemctl",
            &[
                "--user",
                "disable",
                "--now",
                "index-translate-proxy.service",
            ],
        )?;
    }
    #[cfg(target_os = "macos")]
    if launchd_plist_path().is_some_and(|path| path.exists()) {
        uninstall_launchd()?;
    }
    stop(config).await?;
    let mut config = config.clone();
    config.autostart_enabled = false;
    config.save_default()?;
    println!("Autostart removed.");
    Ok(())
}

pub async fn status(config: &AppConfig) -> Result<()> {
    status_with_output(config, true).await
}

pub async fn status_silent(config: &AppConfig) -> Result<()> {
    status_with_output(config, false).await
}

async fn status_with_output(config: &AppConfig, output: bool) -> Result<()> {
    if health_check(config).await {
        if output {
            println!("Proxy is ready at http://127.0.0.1:{}/healthz", config.port);
        }
    } else {
        if output {
            println!("Proxy is not responding on port {}.", config.port);
        }
        anyhow::bail!("proxy is not running");
    }
    Ok(())
}

pub async fn doctor(config: &AppConfig) -> Result<()> {
    config.validate()?;
    println!("Configuration is valid.");
    status(config).await?;
    println!("Testing the upstream API...");
    crate::upstream::self_test(config).await
}

async fn health_check(config: &AppConfig) -> bool {
    let host = match config.host.as_str() {
        "0.0.0.0" | "::" => "127.0.0.1",
        host => host,
    };
    let url = format!("http://{}:{}/healthz", format_host(host), config.port);
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(1))
        .build()
    {
        Ok(client) => client,
        Err(_) => return false,
    };
    match client.get(url).send().await {
        Ok(response) if response.status().is_success() => match response.text().await {
            Ok(body) => body == "Index-Translate Proxy Ready\n",
            Err(_) => false,
        },
        Err(_) => false,
        _ => false,
    }
}

#[cfg(unix)]
async fn stop_pid_file(config: &AppConfig, output: bool) -> Result<()> {
    let path = config
        .pid_file_path()
        .context("could not determine proxy PID file")?;
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if output {
                println!("Proxy is not running.");
            }
            return Ok(());
        }
        Err(error) => return Err(error).context("could not read proxy PID file"),
    };
    let mut lines = contents.lines();
    let pid = lines
        .next()
        .context("PID file is missing process ID")?
        .parse::<u32>()
        .context("PID file contains invalid process ID")?;
    let recorded_config = lines.next().unwrap_or_default();
    let expected_config = config
        .config_path()
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_default();
    if recorded_config != expected_config {
        anyhow::bail!("PID file belongs to a different proxy configuration")
    }
    if !process_matches_proxy(pid, Path::new(&expected_config))? {
        if !health_check(config).await {
            let _ = std::fs::remove_file(path);
            if output {
                println!("Proxy is not running.");
            }
            return Ok(());
        }
        anyhow::bail!("PID file does not identify the proxy process for this configuration")
    }
    let result = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("could not signal the proxy process")?;
    if !result.success() && !health_check(config).await {
        let _ = std::fs::remove_file(path);
        return Ok(());
    }
    for _ in 0..60 {
        if !health_check(config).await {
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("proxy did not stop after SIGTERM")
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn process_matches_proxy(_pid: u32, _config_path: &Path) -> Result<bool> {
    anyhow::bail!("safe process identity checks are not implemented for this Unix platform")
}

#[cfg(target_os = "linux")]
fn process_matches_proxy(pid: u32, config_path: &Path) -> Result<bool> {
    use std::os::unix::ffi::OsStrExt;

    let process_dir = PathBuf::from(format!("/proc/{pid}"));
    let process_executable = match std::fs::read_link(process_dir.join("exe")) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("could not verify proxy executable"),
    };
    let process_executable = process_executable
        .to_string_lossy()
        .strip_suffix(" (deleted)")
        .map(PathBuf::from)
        .unwrap_or(process_executable);
    let process_executable = process_executable
        .canonicalize()
        .context("could not resolve running proxy executable")?;
    let current_executable = std::env::current_exe()?
        .canonicalize()
        .context("could not resolve current executable")?;
    if process_executable != current_executable {
        return Ok(false);
    }

    let command_line = match std::fs::read(process_dir.join("cmdline")) {
        Ok(command_line) => command_line,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("could not verify proxy command line"),
    };
    let arguments = command_line
        .split(|byte| *byte == 0)
        .filter(|argument| !argument.is_empty())
        .collect::<Vec<_>>();
    if !arguments.iter().any(|argument| *argument == b"serve") {
        return Ok(false);
    }

    let mut configured_path = None;
    for (index, argument) in arguments.iter().enumerate() {
        if let Some(value) = argument.strip_prefix(b"--config=") {
            configured_path = Some(PathBuf::from(std::ffi::OsStr::from_bytes(value)));
            break;
        }
        if *argument == b"--config" {
            configured_path = arguments
                .get(index + 1)
                .map(|value| PathBuf::from(std::ffi::OsStr::from_bytes(value)));
            break;
        }
    }
    let configured_path = match configured_path {
        Some(path) => path,
        None => {
            let environment = match std::fs::read(process_dir.join("environ")) {
                Ok(environment) => environment,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error).context("could not inspect proxy environment"),
            };
            let configured_path = environment
                .split(|byte| *byte == 0)
                .find_map(|entry| entry.strip_prefix(b"INDEX_TRANSLATE_CONFIG="))
                .map(|value| PathBuf::from(std::ffi::OsStr::from_bytes(value)));
            match configured_path {
                Some(path) => path,
                None => directories::ProjectDirs::from("", "Bilibili", "IndexTranslateProxy")
                    .context("could not determine default proxy configuration path")?
                    .config_dir()
                    .join("config.toml"),
            }
        }
    };
    let configured_path = if configured_path.is_absolute() {
        configured_path
    } else {
        let process_cwd = std::fs::canonicalize(process_dir.join("cwd"))
            .context("could not resolve proxy working directory")?;
        process_cwd.join(configured_path)
    };
    let configured_path = match std::fs::canonicalize(configured_path) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("could not resolve proxy configuration path"),
    };
    let expected_path = match std::fs::canonicalize(config_path) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("could not resolve expected configuration path"),
    };
    Ok(configured_path == expected_path)
}

#[cfg(target_os = "macos")]
fn process_matches_proxy(pid: u32, config_path: &Path) -> Result<bool> {
    use std::os::raw::{c_char, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;

    #[link(name = "proc")]
    extern "C" {
        fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
    }
    #[link(name = "c")]
    extern "C" {
        fn sysctl(
            name: *mut c_int,
            namelen: u32,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *mut c_void,
            newlen: usize,
        ) -> c_int;
    }

    let mut executable = [0 as c_char; 4096];
    let result = unsafe {
        proc_pidpath(
            pid as c_int,
            executable.as_mut_ptr().cast(),
            executable.len() as u32,
        )
    };
    if result <= 0 {
        return Ok(false);
    }
    let executable_path = unsafe { std::ffi::CStr::from_ptr(executable.as_ptr()) };
    let executable_path =
        PathBuf::from(std::ffi::OsStr::from_bytes(executable_path.to_bytes())).canonicalize()?;
    let current_executable = std::env::current_exe()?.canonicalize()?;
    if executable_path != current_executable {
        return Ok(false);
    }

    let mut mib = [1, 49, pid as c_int]; // CTL_KERN, KERN_PROCARGS2, pid
    let mut buffer_len = 0usize;
    let result = unsafe {
        sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            std::ptr::null_mut(),
            &mut buffer_len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 || buffer_len < std::mem::size_of::<c_int>() {
        return Ok(false);
    }
    let mut process_info = vec![0u8; buffer_len];
    let result = unsafe {
        sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            process_info.as_mut_ptr().cast(),
            &mut buffer_len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return Ok(false);
    }
    process_info.truncate(buffer_len);
    let argc_bytes = match process_info.get(..std::mem::size_of::<c_int>()) {
        Some(bytes) => bytes,
        None => return Ok(false),
    };
    let argc = c_int::from_ne_bytes(argc_bytes.try_into().expect("fixed-size integer"));
    if argc < 2 {
        return Ok(false);
    }
    let Some(executable_end) = process_info
        .get(std::mem::size_of::<c_int>()..)
        .and_then(|remaining| remaining.iter().position(|byte| *byte == 0))
    else {
        return Ok(false);
    };
    let mut offset = std::mem::size_of::<c_int>() + executable_end + 1;
    while process_info.get(offset) == Some(&0) {
        offset += 1;
    }
    let raw_arguments = process_info.get(offset..).unwrap_or_default();
    let arguments = raw_arguments
        .split(|byte| *byte == 0)
        .filter(|argument| !argument.is_empty())
        .take(argc as usize)
        .collect::<Vec<_>>();
    if arguments.len() != argc as usize || !arguments.iter().any(|argument| *argument == b"serve") {
        return Ok(false);
    }
    let mut configured_path = None;
    for (index, argument) in arguments.iter().enumerate() {
        if let Some(value) = argument.strip_prefix(b"--config=") {
            configured_path = Some(PathBuf::from(std::ffi::OsStr::from_bytes(value)));
            break;
        }
        if *argument == b"--config" {
            configured_path = arguments
                .get(index + 1)
                .map(|value| PathBuf::from(std::ffi::OsStr::from_bytes(value)));
            break;
        }
    }
    let configured_path = match configured_path {
        Some(path) => path,
        None => directories::ProjectDirs::from("", "Bilibili", "IndexTranslateProxy")
            .context("could not determine default proxy configuration path")?
            .config_dir()
            .join("config.toml"),
    };
    let configured_path = match std::fs::canonicalize(configured_path) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("could not resolve proxy configuration path"),
    };
    let expected_path = match std::fs::canonicalize(config_path) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("could not resolve expected configuration path"),
    };
    Ok(configured_path == expected_path)
}

#[cfg(target_os = "linux")]
fn systemd_service_is_enabled() -> Result<bool> {
    let status = Command::new("systemctl")
        .args([
            "--user",
            "is-enabled",
            "--quiet",
            "index-translate-proxy.service",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("could not inspect systemd user service")?;
    Ok(status.success())
}

#[cfg(target_os = "linux")]
fn systemd_unit_path() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|dirs| {
        dirs.home_dir()
            .join(".config/systemd/user/index-translate-proxy.service")
    })
}

fn format_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

#[cfg(windows)]
fn windows_launcher_path(executable: &Path) -> Option<PathBuf> {
    let adjacent = executable.with_file_name("start_hidden.vbs");
    if adjacent.is_file() {
        return Some(adjacent);
    }
    executable
        .ancestors()
        .skip(1)
        .find(|directory| {
            directory.join("Cargo.toml").is_file() && directory.join("start_hidden.vbs").is_file()
        })
        .map(|directory| directory.join("start_hidden.vbs"))
}

#[cfg(windows)]
fn autostart_is_enabled() -> Result<bool> {
    Ok(windows_autostart_command()?.is_some())
}

#[cfg(windows)]
fn windows_autostart_command() -> Result<Option<String>> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let run_key = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
        winreg::enums::KEY_QUERY_VALUE,
    )?;
    match run_key.get_value::<String, _>("IndexTranslateProxy") {
        Ok(command) => Ok(Some(command)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
fn install_windows(config_path: &Path, silent: bool) -> Result<()> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let run_key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
            winreg::enums::KEY_SET_VALUE,
        )
        .context("could not open current-user startup registry key")?;
    run_key.set_value(
        "IndexTranslateProxy",
        &windows_autostart_startup_command(config_path, silent)?,
    )?;
    Ok(())
}

#[cfg(windows)]
fn windows_autostart_startup_command(config_path: &Path, silent: bool) -> Result<String> {
    let executable = std::env::current_exe()?;
    let launcher = windows_launcher_path(&executable)
        .context("start_hidden.vbs is required to register a Windows startup entry")?;
    let mode = if silent { "--silent" } else { "--visible" };
    Ok(format!(
        "wscript.exe \"{}\" {} --config \"{}\"",
        launcher.display(),
        mode,
        config_path.display()
    ))
}

fn windows_startup_mode(command: &str) -> Option<String> {
    let argument_start = command.to_ascii_lowercase().find("wscript.exe")?;
    let arguments = command[argument_start + "wscript.exe".len()..]
        .split_whitespace()
        .collect::<Vec<_>>();
    arguments
        .iter()
        .find(|argument| **argument == "--silent" || **argument == "--visible")
        .map(|argument| (*argument).to_owned())
}

fn windows_startup_is_silent(command: &str) -> bool {
    if command.to_ascii_lowercase().contains("wscript.exe") {
        windows_startup_mode(command)
            .map(|mode| mode == "--silent")
            .unwrap_or(true)
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{windows_autostart_startup_command, windows_startup_mode};
    use std::path::Path;

    #[test]
    fn windows_startup_command_records_visibility_mode() {
        let config = Path::new(r"C:\Users\test\config.toml");
        let silent = windows_autostart_startup_command(config, true).unwrap();
        let visible = windows_autostart_startup_command(config, false).unwrap();

        assert!(silent.contains("--silent"));
        assert!(visible.contains("--visible"));
        assert!(silent.contains(r#"--config "C:\Users\test\config.toml""#));
        assert!(visible.contains(r#"--config "C:\Users\test\config.toml""#));
        assert_eq!(windows_startup_mode(&silent).as_deref(), Some("--silent"));
        assert_eq!(windows_startup_mode(&visible).as_deref(), Some("--visible"));
    }

    #[test]
    fn startup_mode_ignores_switch_like_text_in_paths() {
        assert_eq!(
            windows_startup_mode(
                r#"wscript.exe "C:\silent\start_hidden.vbs" --visible --config "C:\silent\config.toml""#
            ),
            Some("--visible".to_owned())
        );
        assert_eq!(
            windows_startup_mode(
                r#"wscript.exe "C:\config\start_hidden.vbs" --silent --config "C:\visible\config.toml""#
            ),
            Some("--silent".to_owned())
        );
    }

    #[test]
    fn legacy_startup_entries_default_to_silent() {
        assert_eq!(
            windows_startup_mode(r#"wscript.exe "C:\start_hidden.vbs" --config "C:\config.toml""#),
            None
        );
    }

    #[test]
    fn windows_startup_mode_is_case_insensitive() {
        assert_eq!(
            windows_startup_mode(r#"WScript.exe "C:\start_hidden.vbs" --visible"#),
            Some("--visible".to_owned())
        );
    }
}

#[cfg(windows)]
async fn stop_windows(config: &AppConfig) -> Result<()> {
    let executable = std::env::current_exe()?;
    let exe_text = executable.to_string_lossy().replace('\'', "''");
    let config_path = config
        .config_path()
        .context("could not determine proxy configuration path")?;
    let config_text = config_path.to_string_lossy().replace('\'', "''");
    let implicit_config_path = std::env::var_os("INDEX_TRANSLATE_CONFIG")
        .map(PathBuf::from)
        .or_else(|| {
            directories::ProjectDirs::from("", "Bilibili", "IndexTranslateProxy")
                .map(|dirs| dirs.config_dir().join("config.toml"))
        });
    let command_line_config_filter = if implicit_config_path.as_deref()
        == Some(config_path.as_path())
    {
        format!(
            "($_.CommandLine.IndexOf('{config_text}',[StringComparison]::OrdinalIgnoreCase) -ge 0 -or $_.CommandLine -notmatch '--config')"
        )
    } else {
        format!(
            "($_.CommandLine.IndexOf('{config_text}',[StringComparison]::OrdinalIgnoreCase) -ge 0)"
        )
    };
    let launcher_filter = windows_launcher_path(&executable).map(|launcher| {
        format!(
            "$w=Get-CimInstance Win32_Process | Where-Object {{ $_.Name -eq 'wscript.exe' -and $_.CommandLine.IndexOf('{}',[StringComparison]::OrdinalIgnoreCase) -ge 0 -and {command_line_config_filter} }}; foreach($item in $w) {{ taskkill.exe /PID $item.ProcessId /T /F | Out-Null }}; Start-Sleep -Milliseconds 300;",
            launcher.to_string_lossy().replace('\'', "''")
        )
    }).unwrap_or_default();
    let ps = format!(
        "{launcher_filter} $p=Get-CimInstance Win32_Process | Where-Object {{ $_.ExecutablePath -eq '{exe_text}' -and $_.CommandLine -match ' serve( |$)' -and {command_line_config_filter} }}; $p | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}"
    );
    let result = tokio::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .context("could not locate proxy process with PowerShell")?;
    if !result.success() && !health_check(config).await {
        return Ok(());
    }
    for _ in 0..10 {
        if !health_check(config).await {
            return Ok(());
        }
        sleep(Duration::from_millis(300)).await;
    }
    if health_check(config).await {
        anyhow::bail!("proxy is still responding after stop")
    }
    Ok(())
}

#[cfg(windows)]
fn uninstall_windows() -> Result<()> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
    use winreg::RegKey;
    let root = RegKey::predef(HKEY_CURRENT_USER);
    let run_key = root.open_subkey_with_flags(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
        KEY_SET_VALUE,
    )?;
    match run_key.delete_value("IndexTranslateProxy") {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn install_systemd(config: &AppConfig, config_path: &Path) -> Result<()> {
    let unit_dir = directories::BaseDirs::new()
        .context("could not find home directory")?
        .home_dir()
        .join(".config/systemd/user");
    std::fs::create_dir_all(&unit_dir)?;
    let executable = std::env::current_exe()?;
    let unit = format!(
        "[Unit]\nDescription=Index-Translate Local Proxy\n\n[Service]\nType=simple\nEnvironment=INDEX_TRANSLATE_AUTOSTART_SILENT={}\nExecStart=\"{}\" serve --config=\"{}\"\nWorkingDirectory=\"{}\"\nRestart=on-failure\nRestartSec=5\nTimeoutStopSec=30\n\n[Install]\nWantedBy=default.target\n",
        if config.autostart_silent { 1 } else { 0 },
        executable.display(), config_path.display(), executable.parent().unwrap_or(Path::new(".")).display()
    );
    std::fs::write(unit_dir.join("index-translate-proxy.service"), unit)?;
    run_service("systemctl", &["--user", "daemon-reload"])?;
    set_stored_autostart_preferences(config, true)?;
    run_service(
        "systemctl",
        &["--user", "enable", "--now", "index-translate-proxy.service"],
    )
}

#[cfg(target_os = "linux")]
fn run_service(program: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(program)
        .args(args)
        .status()
        .with_context(|| format!("could not run {program}"))?;
    if !status.success() {
        anyhow::bail!("{program} {:?} failed with {status}", args);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn install_launchd(config_path: &Path, silent: bool) -> Result<()> {
    let home = directories::BaseDirs::new()
        .context("could not find home directory")?
        .home_dir()
        .to_path_buf();
    let dir = home.join("Library/LaunchAgents");
    std::fs::create_dir_all(&dir)?;
    let executable = std::env::current_exe()?;
    let label = "com.index.translate.proxy";
    let domain = launchd_domain()?;
    let plist = dir.join(format!("{label}.plist"));
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\"><plist version=\"1.0\"><dict><key>Label</key><string>{label}</string><key>ProgramArguments</key><array><string>{}</string><string>serve</string><string>--config</string><string>{}</string></array><key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>StandardOutPath</key><string>{}</string><key>StandardErrorPath</key><string>{}</string><key>ProcessType</key><string>{}</string></dict></plist>",
        xml_escape(&executable.to_string_lossy()), xml_escape(&config_path.to_string_lossy()),
        xml_escape(&home.join("Library/Logs/IndexTranslateProxy.out.log").to_string_lossy()),
        xml_escape(&home.join("Library/Logs/IndexTranslateProxy.err.log").to_string_lossy()),
        if silent { "Background" } else { "Interactive" }
    );
    std::fs::write(&plist, body)?;
    if let Ok(loaded) = Command::new("launchctl")
        .args(["print", &format!("{domain}/{label}")])
        .status()
    {
        if loaded.success() {
            stop_launchd()?;
        }
    }
    run_service(
        "launchctl",
        &[
            "bootstrap",
            &domain,
            plist.to_str().context("non-UTF8 launchd path")?,
        ],
    )
}

#[cfg(target_os = "macos")]
fn stop_launchd() -> Result<()> {
    let domain = launchd_domain()?;
    let service = format!("{domain}/com.index.translate.proxy");
    let loaded = Command::new("launchctl")
        .args(["print", &service])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("could not inspect launchd service")?;
    if !loaded.success() {
        return Ok(());
    }
    run_service("launchctl", &["bootout", &service])
}

#[cfg(target_os = "macos")]
fn launchd_domain() -> Result<String> {
    let output = Command::new("id")
        .arg("-u")
        .output()
        .context("could not determine current user ID")?;
    if !output.status.success() {
        anyhow::bail!("could not determine current user ID")
    }
    let uid = String::from_utf8(output.stdout)?.trim().to_owned();
    if uid.is_empty() || !uid.bytes().all(|byte| byte.is_ascii_digit()) {
        anyhow::bail!("current user ID is invalid")
    }
    Ok(format!("gui/{uid}"))
}

#[cfg(target_os = "macos")]
fn launchd_service_is_loaded() -> Result<bool> {
    let service = format!("{}/com.index.translate.proxy", launchd_domain()?);
    Ok(Command::new("launchctl")
        .args(["print", &service])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("could not inspect launchd service")?
        .success())
}

#[cfg(target_os = "macos")]
fn launchd_plist_path() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|dirs| {
        dirs.home_dir()
            .join("Library/LaunchAgents/com.index.translate.proxy.plist")
    })
}

#[cfg(target_os = "macos")]
fn uninstall_launchd() -> Result<()> {
    stop_launchd()?;
    let path = launchd_plist_path().context("could not find home directory")?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(target_os = "macos")]
fn run_service(program: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(program)
        .args(args)
        .status()
        .with_context(|| format!("could not run {program}"))?;
    if !status.success() {
        anyhow::bail!("{program} {:?} failed with {status}", args);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\"', "&quot;")
        .replace('\'', "&apos;")
}

#[allow(dead_code)]
fn _path_is_file(path: &PathBuf) -> bool {
    Path::new(path).is_file()
}
