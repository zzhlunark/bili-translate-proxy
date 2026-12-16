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
    let path = config.save_default()?;
    #[cfg(windows)]
    install_windows(&path)?;
    #[cfg(target_os = "linux")]
    install_systemd(&path)?;
    #[cfg(target_os = "macos")]
    install_launchd(&path)?;
    println!("Autostart installed with configuration {}", path.display());
    start_background(&config).await?;
    Ok(())
}

pub async fn start_background(config: &AppConfig) -> Result<()> {
    if health_check(config).await {
        println!("Proxy is already running on port {}.", config.port);
        return Ok(());
    }
    let executable = std::env::current_exe().context("could not locate proxy executable")?;
    let config_path = config.save_default()?;
    let mut command = Command::new(&executable);
    command
        .arg("serve")
        .arg("--config")
        .arg(&config_path)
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
    #[cfg(windows)]
    stop_windows(config).await?;
    #[cfg(target_os = "linux")]
    if systemd_unit_exists() {
        run_service(
            "systemctl",
            &["--user", "stop", "index-translate-proxy.service"],
        )?;
    }
    #[cfg(unix)]
    if health_check(config).await {
        stop_pid_file(config).await?;
    }
    #[cfg(target_os = "macos")]
    if health_check(config).await {
        stop_launchd()?;
    }
    if health_check(config).await {
        anyhow::bail!("proxy is still responding after stop")
    }
    println!("Proxy stopped.");
    Ok(())
}

pub async fn uninstall(config: &AppConfig) -> Result<()> {
    #[cfg(windows)]
    uninstall_windows()?;
    #[cfg(target_os = "linux")]
    if systemd_unit_exists() {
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
    println!("Autostart removed.");
    Ok(())
}

pub async fn status(config: &AppConfig) -> Result<()> {
    if health_check(config).await {
        println!("Proxy is ready at http://127.0.0.1:{}/healthz", config.port);
    } else {
        println!("Proxy is not responding on port {}.", config.port);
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
async fn stop_pid_file(config: &AppConfig) -> Result<()> {
    use std::process::Stdio;
    let path = config
        .pid_file_path()
        .context("could not determine proxy PID file")?;
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            println!("Proxy is not running.");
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

#[cfg(target_os = "linux")]
fn systemd_unit_exists() -> bool {
    directories::BaseDirs::new()
        .map(|dirs| {
            dirs.home_dir()
                .join(".config/systemd/user/index-translate-proxy.service")
                .exists()
        })
        .unwrap_or(false)
}

fn format_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

#[cfg(windows)]
fn install_windows(config_path: &Path) -> Result<()> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let run_key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
            winreg::enums::KEY_SET_VALUE,
        )
        .context("could not open current-user startup registry key")?;
    let executable = std::env::current_exe()?;
    let launcher = executable.with_file_name("start_hidden.vbs");
    if launcher.exists() {
        run_key.set_value(
            "IndexTranslateProxy",
            &format!("wscript.exe \"{}\"", launcher.display()),
        )?;
    } else {
        run_key.set_value(
            "IndexTranslateProxy",
            &format!(
                "\"{}\" serve --config \"{}\"",
                executable.display(),
                config_path.display()
            ),
        )?;
    }
    Ok(())
}

#[cfg(windows)]
async fn stop_windows(config: &AppConfig) -> Result<()> {
    let executable = std::env::current_exe()?;
    let exe_text = executable.to_string_lossy().replace('\'', "''");
    let ps = format!(
        "$p=Get-CimInstance Win32_Process | Where-Object {{ $_.ExecutablePath -eq '{exe_text}' -and $_.CommandLine -match ' serve( |$)' }}; $p | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}"
    );
    let result = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
        .status()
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
fn install_systemd(config_path: &Path) -> Result<()> {
    let unit_dir = directories::BaseDirs::new()
        .context("could not find home directory")?
        .home_dir()
        .join(".config/systemd/user");
    std::fs::create_dir_all(&unit_dir)?;
    let executable = std::env::current_exe()?;
    let unit = format!(
        "[Unit]\nDescription=Index-Translate Local Proxy\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\nType=simple\nExecStart=\"{}\" serve --config=\"{}\"\nWorkingDirectory=\"{}\"\nRestart=on-failure\nRestartSec=5\nTimeoutStopSec=30\n\n[Install]\nWantedBy=default.target\n",
        executable.display(), config_path.display(), executable.parent().unwrap_or(Path::new(".")).display()
    );
    std::fs::write(unit_dir.join("index-translate-proxy.service"), unit)?;
    run_service("systemctl", &["--user", "daemon-reload"])?;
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
fn install_launchd(config_path: &Path) -> Result<()> {
    let home = directories::BaseDirs::new()
        .context("could not find home directory")?
        .home_dir()
        .to_path_buf();
    let dir = home.join("Library/LaunchAgents");
    std::fs::create_dir_all(&dir)?;
    let executable = std::env::current_exe()?;
    let label = "com.index.translate.proxy";
    let plist = dir.join(format!("{label}.plist"));
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\"><plist version=\"1.0\"><dict><key>Label</key><string>{label}</string><key>ProgramArguments</key><array><string>{}</string><string>serve</string><string>--config</string><string>{}</string></array><key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>StandardOutPath</key><string>{}</string><key>StandardErrorPath</key><string>{}</string></dict></plist>",
        xml_escape(&executable.to_string_lossy()), xml_escape(&config_path.to_string_lossy()),
        xml_escape(&home.join("Library/Logs/IndexTranslateProxy.out.log").to_string_lossy()),
        xml_escape(&home.join("Library/Logs/IndexTranslateProxy.err.log").to_string_lossy())
    );
    std::fs::write(&plist, body)?;
    run_service(
        "launchctl",
        &[
            "bootstrap",
            "gui/501",
            plist.to_str().context("non-UTF8 launchd path")?,
        ],
    )
}

#[cfg(target_os = "macos")]
fn stop_launchd() -> Result<()> {
    run_service(
        "launchctl",
        &["bootout", "gui/501/com.index.translate.proxy"],
    )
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
