mod config;
mod lifecycle;
mod server;
mod tui;
mod upstream;

use anyhow::Result;
use clap::{Parser, Subcommand};
use config::{AppConfig, ProxyMode};
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "index-translate-proxy",
    version,
    about = "Local OpenAI-compatible Bilibili translation proxy"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[arg(long, global = true, env = "INDEX_TRANSLATE_CONFIG")]
    config: Option<PathBuf>,

    #[arg(long, global = true)]
    host: Option<String>,

    #[arg(short, long, global = true)]
    port: Option<u16>,

    #[arg(short, long, global = true)]
    model: Option<String>,

    #[arg(long, global = true)]
    api_base: Option<String>,

    #[arg(long, global = true, env = "INDEX_TRANSLATE_UPSTREAM_PROXY")]
    upstream_proxy: Option<String>,

    #[arg(long, global = true, value_enum)]
    proxy_mode: Option<ProxyMode>,

    #[arg(long, global = true)]
    max_inflight: Option<usize>,

    #[arg(long, global = true)]
    max_request_bytes: Option<usize>,

    #[arg(long, global = true)]
    max_aggregate_requests: Option<usize>,

    #[arg(long, global = true)]
    max_buffer_memory_bytes: Option<usize>,
}

#[derive(Debug, Subcommand)]
enum Command {
    Serve,
    /// Open the interactive terminal UI. Exiting leaves the proxy running.
    Menu,
    /// Start the proxy in the background without changing autostart settings.
    Start,
    Test,
    Setup,
    /// Enable login startup and start the proxy.
    Enable,
    Install,
    Stop,
    /// Disable login startup and stop the proxy.
    Disable,
    Uninstall,
    Status,
    Restart,
    Doctor,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let command = cli
        .command
        .as_ref()
        .map(|command| match command {
            Command::Serve => Command::Serve,
            Command::Menu => Command::Menu,
            Command::Start => Command::Start,
            Command::Test => Command::Test,
            Command::Setup => Command::Setup,
            Command::Enable => Command::Enable,
            Command::Install => Command::Install,
            Command::Stop => Command::Stop,
            Command::Disable => Command::Disable,
            Command::Uninstall => Command::Uninstall,
            Command::Status => Command::Status,
            Command::Restart => Command::Restart,
            Command::Doctor => Command::Doctor,
        })
        .unwrap_or(Command::Menu);
    if matches!(&command, Command::Menu)
        && (!std::io::IsTerminal::is_terminal(&std::io::stdin())
            || !std::io::IsTerminal::is_terminal(&std::io::stdout()))
    {
        anyhow::bail!("the interactive menu requires an attached terminal");
    }
    if !matches!(&command, Command::Menu) {
        init_logging();
    }
    let mut config = AppConfig::load(cli.config.as_deref())?;
    config.apply_cli(&cli);

    match command {
        Command::Serve => server::run(config).await,
        Command::Menu => tui::run(&config).await,
        Command::Start => lifecycle::start_background(&config).await,
        Command::Test => upstream::self_test(&config).await,
        Command::Setup => lifecycle::setup(config).await,
        Command::Enable => lifecycle::enable_autostart(&config).await,
        Command::Install => lifecycle::install(config).await,
        Command::Stop => lifecycle::stop(&config).await,
        Command::Disable => lifecycle::disable_and_stop(&config).await,
        Command::Uninstall => lifecycle::uninstall(&config).await,
        Command::Status => lifecycle::status(&config).await,
        Command::Restart => {
            lifecycle::stop(&config).await?;
            lifecycle::start_background(&config).await
        }
        Command::Doctor => lifecycle::doctor(&config).await,
    }
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .try_init();
}

#[cfg(windows)]
mod windows_clipboard;
