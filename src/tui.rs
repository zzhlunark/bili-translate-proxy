use crate::config::AppConfig;
use crate::lifecycle;
use crate::upstream;
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Terminal;
use std::io::{self, Stdout};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tracing_subscriber::EnvFilter;

const MENU_ITEMS: [&str; 8] = [
    "Start in background",
    "Stop proxy",
    "Restart proxy",
    "Enable start on login",
    "Disable start on login and stop",
    "Show status",
    "Test upstream",
    "Exit",
];

#[derive(Clone, Copy)]
enum Action {
    Start,
    Stop,
    Restart,
    Enable,
    Disable,
    Status,
    Test,
}

pub async fn run(config: &AppConfig) -> Result<()> {
    let saved_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(saved_filter)
        .with_target(false)
        .with_ansi(false)
        .with_writer(io::sink)
        .try_init();
    enable_raw_mode()?;
    let mut cleanup = TerminalCleanup { active: true };
    execute!(io::stdout(), EnterAlternateScreen)?;
    let result = {
        let backend = CrosstermBackend::new(io::stdout());
        match Terminal::new(backend) {
            Ok(mut terminal) => {
                let result = run_loop(&mut terminal, config).await;
                terminal.show_cursor()?;
                result
            }
            Err(error) => Err(error.into()),
        }
    };
    cleanup.restore()?;
    result
}

struct TerminalCleanup {
    active: bool,
}

impl TerminalCleanup {
    fn restore(&mut self) -> Result<()> {
        if self.active {
            disable_raw_mode()?;
            execute!(io::stdout(), LeaveAlternateScreen)?;
            self.active = false;
        }
        Ok(())
    }
}

impl Drop for TerminalCleanup {
    fn drop(&mut self) {
        if self.active {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), LeaveAlternateScreen);
        }
    }
}

async fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    config: &AppConfig,
) -> Result<()> {
    let mut selected = 0usize;
    let mut list_state = ListState::default();
    list_state.select(Some(selected));
    let mut message = String::from("Ready. Use ↑/↓ and Enter, or press 1-8.");
    let mut task: Option<JoinHandle<Result<String>>> = None;
    let mut last_draw = Instant::now();

    loop {
        if let Some(handle) = task.as_ref() {
            if handle.is_finished() {
                let handle = task.take().expect("task exists");
                message = match handle.await {
                    Ok(Ok(message)) => message,
                    Ok(Err(error)) => format!("Error: {error}"),
                    Err(error) => format!("Task failed: {error}"),
                };
            }
        }

        if last_draw.elapsed() >= Duration::from_millis(50) {
            terminal.draw(|frame| {
                let area = frame.area();
                let layout = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length(3),
                        Constraint::Min(8),
                        Constraint::Length(3),
                    ])
                    .split(area);

                let title = Paragraph::new("Index-Translate Proxy  •  TUI")
                    .style(
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )
                    .block(Block::default().borders(Borders::ALL).title("Control"));
                frame.render_widget(title, layout[0]);

                let items = MENU_ITEMS
                    .iter()
                    .enumerate()
                    .map(|(index, item)| ListItem::new(format!("{}  {}", index + 1, item)))
                    .collect::<Vec<_>>();
                let list = List::new(items)
                    .block(Block::default().borders(Borders::ALL).title("Actions"))
                    .highlight_style(Style::default().bg(Color::Blue).fg(Color::White))
                    .highlight_symbol("> ");
                frame.render_stateful_widget(list, layout[1], &mut list_state);

                let status = if task.is_some() {
                    format!("Working...  {message}")
                } else {
                    message.clone()
                };
                let footer = Paragraph::new(status).wrap(Wrap { trim: true }).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Status • q/Esc exits"),
                );
                frame.render_widget(footer, layout[2]);
            })?;
            last_draw = Instant::now();
        }

        if event::poll(Duration::ZERO)? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match key.code {
                    KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
                        if task.is_none() {
                            return Ok(());
                        }
                        message =
                            "Wait for the current action to finish before exiting.".to_owned();
                    }
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if task.is_none() {
                            return Ok(());
                        }
                        message =
                            "Wait for the current action to finish before exiting.".to_owned();
                    }
                    KeyCode::Char('0') => {
                        if task.is_none() {
                            return Ok(());
                        }
                        message =
                            "Wait for the current action to finish before exiting.".to_owned();
                    }
                    KeyCode::Up | KeyCode::Char('k') | KeyCode::Char('K') => {
                        selected = selected.saturating_sub(1);
                        list_state.select(Some(selected));
                    }
                    KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('J') => {
                        selected = (selected + 1).min(MENU_ITEMS.len() - 1);
                        list_state.select(Some(selected));
                    }
                    KeyCode::Char(digit @ '1'..='8') => {
                        selected = (digit as usize) - ('1' as usize);
                        list_state.select(Some(selected));
                        if selected == MENU_ITEMS.len() - 1 {
                            if task.is_none() {
                                return Ok(());
                            }
                            message =
                                "Wait for the current action to finish before exiting.".to_owned();
                            continue;
                        }
                        if task.is_none() {
                            task = Some(tokio::spawn(run_action(
                                action_for(selected),
                                config.clone(),
                            )));
                        }
                    }
                    KeyCode::Enter => {
                        if selected == MENU_ITEMS.len() - 1 {
                            if task.is_none() {
                                return Ok(());
                            }
                            message =
                                "Wait for the current action to finish before exiting.".to_owned();
                            continue;
                        }
                        if task.is_none() {
                            task = Some(tokio::spawn(run_action(
                                action_for(selected),
                                config.clone(),
                            )));
                        }
                    }
                    _ => {}
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn action_for(index: usize) -> Action {
    match index {
        0 => Action::Start,
        1 => Action::Stop,
        2 => Action::Restart,
        3 => Action::Enable,
        4 => Action::Disable,
        5 => Action::Status,
        _ => Action::Test,
    }
}

async fn run_action(action: Action, config: AppConfig) -> Result<String> {
    match action {
        Action::Start => {
            lifecycle::start_background_silent(&config).await?;
            Ok(format!("Proxy started on port {}.", config.port))
        }
        Action::Stop => {
            lifecycle::stop_silent(&config).await?;
            Ok("Proxy stopped.".to_owned())
        }
        Action::Restart => {
            lifecycle::stop_silent(&config).await?;
            lifecycle::start_background_silent(&config).await?;
            Ok(format!("Proxy restarted on port {}.", config.port))
        }
        Action::Enable => {
            lifecycle::enable_autostart_silent(&config).await?;
            Ok("Autostart enabled and proxy started.".to_owned())
        }
        Action::Disable => {
            lifecycle::disable_and_stop_silent(&config).await?;
            Ok("Autostart disabled and proxy stopped.".to_owned())
        }
        Action::Status => {
            lifecycle::status_silent(&config).await?;
            Ok(format!("Proxy is ready at 127.0.0.1:{}", config.port))
        }
        Action::Test => {
            upstream::self_test_silent(&config).await?;
            Ok("Upstream test passed.".to_owned())
        }
    }
}
