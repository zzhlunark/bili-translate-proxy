use crate::config::AppConfig;
use crate::lifecycle;
use crate::upstream;
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{text::Line, text::Span, Terminal};
use std::io::{self, Stdout};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tracing_subscriber::EnvFilter;

const MENU_ITEMS: [&str; 10] = [
    "启动代理",
    "停止代理",
    "重启代理",
    "开机自启动",
    "静默启动",
    "查看状态",
    "测试上游连接",
    "复制模型名称",
    "复制 Base URL",
    "复制 API Key",
];

#[derive(Clone, Copy)]
enum Action {
    Start,
    Stop,
    Restart,
    ToggleAutostart,
    ToggleSilent,
    Status,
    Test,
}

struct ViewState {
    selected: usize,
    running: bool,
    autostart: bool,
    silent: bool,
    hovered_copy: Option<usize>,
    message: String,
    task: Option<JoinHandle<Result<String>>>,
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
    execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture)?;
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
            execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen)?;
            self.active = false;
        }
        Ok(())
    }
}

impl Drop for TerminalCleanup {
    fn drop(&mut self) {
        if self.active {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
        }
    }
}

async fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    config: &AppConfig,
) -> Result<()> {
    let mut view = ViewState {
        selected: 0,
        running: lifecycle::proxy_running(config).await,
        autostart: lifecycle::autostart_enabled(config).await?,
        silent: lifecycle::autostart_silent(config).await?,
        hovered_copy: None,
        message: String::from(
            "方向键选择，Enter 执行；1–7 执行操作，8/9/0 复制模型、地址和 API Key",
        ),
        task: None,
    };
    let mut list_state = ListState::default();
    list_state.select(Some(view.selected));
    let mut last_draw = Instant::now();

    loop {
        if let Some(handle) = view.task.as_ref() {
            if handle.is_finished() {
                let handle = view.task.take().expect("task exists");
                view.message = match handle.await {
                    Ok(Ok(message)) => message,
                    Ok(Err(error)) => format!("操作失败：{error}"),
                    Err(error) => format!("操作任务失败：{error}"),
                };
                view.running = lifecycle::proxy_running(config).await;
                view.autostart = lifecycle::autostart_enabled(config).await?;
                view.silent = lifecycle::autostart_silent(config).await?;
            }
        }

        if last_draw.elapsed() >= Duration::from_millis(50) {
            terminal.draw(|frame| draw(frame, config, &view, &mut list_state))?;
            last_draw = Instant::now();
        }

        if event::poll(Duration::from_millis(20))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if handle_key(key.code, key.modifiers, config, &mut view, &mut list_state)? {
                        return Ok(());
                    }
                }
                Event::Mouse(mouse) => {
                    let size = terminal.size()?;
                    let area = ratatui::layout::Rect::new(0, 0, size.width, size.height);
                    view.hovered_copy = hit_test_copy_button(area, mouse.column, mouse.row, config);
                    if matches!(
                        mouse.kind,
                        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left)
                    ) {
                        handle_click(
                            mouse.column,
                            mouse.row,
                            area,
                            config,
                            &mut view,
                            &mut list_state,
                        )?;
                    }
                }
                _ => {}
            }
        }
        tokio::task::yield_now().await;
    }
}

fn draw(
    frame: &mut ratatui::Frame<'_>,
    config: &AppConfig,
    view: &ViewState,
    list_state: &mut ListState,
) {
    let area = frame.area();
    let Some(layout) = layout_areas(area) else {
        let message = Paragraph::new("终端高度至少需要 20 行，请放大窗口后继续。")
            .block(Block::default().borders(Borders::ALL).title("控制台"));
        frame.render_widget(message, area);
        return;
    };

    let title = Paragraph::new("哔哩哔哩 · Index-Translate 本地代理")
        .style(
            Style::default()
                .fg(Color::Rgb(245, 67, 129))
                .add_modifier(Modifier::BOLD),
        )
        .block(Block::default().borders(Borders::ALL).title("控制台"));
    frame.render_widget(title, layout[0]);

    let items = MENU_ITEMS
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let state = menu_state_text(view, index);
            let label = state.map_or_else(
                || format!("{}  {item}", index + 1),
                |value| format!("{}  {item}  [{value}]", index + 1),
            );
            ListItem::new(label)
        })
        .collect::<Vec<_>>();
    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title("服务与设置"))
        .highlight_style(
            Style::default()
                .bg(Color::Rgb(43, 103, 233))
                .fg(Color::White),
        )
        .highlight_symbol("› ");
    frame.render_stateful_widget(list, layout[1], list_state);

    let base_url = format!("http://127.0.0.1:{}/v1", config.port);
    let details = Paragraph::new(vec![
        connection_line("模型", &config.model, 8, view.hovered_copy),
        connection_line("Base URL", &base_url, 9, view.hovered_copy),
        connection_line("API Key", "index", 0, view.hovered_copy),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title("客户端连接信息"),
    );
    frame.render_widget(details, layout[2]);

    let status = if view.task.is_some() {
        format!("正在执行…  {}", view.message)
    } else {
        view.message.clone()
    };
    let footer = Paragraph::new(status).wrap(Wrap { trim: true }).block(
        Block::default()
            .borders(Borders::ALL)
            .title("状态 · q / Esc 退出"),
    );
    frame.render_widget(footer, layout[3]);
}

fn connection_line(
    label: &str,
    value: &str,
    shortcut: u8,
    hovered_copy: Option<usize>,
) -> Line<'static> {
    let icon = match shortcut {
        0 => "[复制] [0]",
        8 => "[复制] [8]",
        9 => "[复制] [9]",
        _ => "[复制]",
    };
    let field_index = match shortcut {
        8 => 7,
        9 => 8,
        _ => 9,
    };
    let mut button_style = Style::default().fg(Color::Cyan);
    if hovered_copy == Some(field_index) {
        button_style = button_style.add_modifier(Modifier::UNDERLINED);
    }
    Line::from(vec![
        Span::styled(format!("{label}  "), Style::default().fg(Color::DarkGray)),
        Span::raw(value.to_owned()),
        Span::raw("  "),
        Span::styled(icon, button_style),
    ])
}

fn layout_areas(area: ratatui::layout::Rect) -> Option<[ratatui::layout::Rect; 4]> {
    if area.height < 20 {
        return None;
    }
    let constraints = if area.height >= 27 {
        [
            Constraint::Length(3),
            Constraint::Min(12),
            Constraint::Length(7),
            Constraint::Length(5),
        ]
    } else {
        [
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(6),
            Constraint::Length(3),
        ]
    };
    let areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);
    Some([areas[0], areas[1], areas[2], areas[3]])
}

fn menu_state_text(view: &ViewState, index: usize) -> Option<&'static str> {
    match index {
        0 => Some(status_label(view.running)),
        3 => Some(status_label(view.autostart)),
        4 => Some(status_label(view.silent)),
        _ => None,
    }
}

fn handle_key(
    code: KeyCode,
    modifiers: KeyModifiers,
    config: &AppConfig,
    view: &mut ViewState,
    list_state: &mut ListState,
) -> Result<bool> {
    match code {
        KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
            return request_exit(view);
        }
        KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
            return request_exit(view);
        }
        KeyCode::Up | KeyCode::Char('k') | KeyCode::Char('K') => {
            view.selected = view.selected.saturating_sub(1);
            list_state.select(Some(view.selected));
        }
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Char('J') => {
            view.selected = (view.selected + 1).min(MENU_ITEMS.len() - 1);
            list_state.select(Some(view.selected));
        }
        KeyCode::Char(digit @ '1'..='7') => {
            view.selected = (digit as usize) - '1' as usize;
            list_state.select(Some(view.selected));
            execute_action(view.selected, config, view);
        }
        KeyCode::Char('8') => copy_field("模型", &config.model, &mut view.message),
        KeyCode::Char('9') => copy_field(
            "Base URL",
            &format!("http://127.0.0.1:{}/v1", config.port),
            &mut view.message,
        ),
        KeyCode::Char('0') => copy_field("API Key", "index", &mut view.message),
        KeyCode::Char('t') | KeyCode::Char('T') => {
            if view.task.is_none() {
                execute_action(3, config, view);
            }
        }
        KeyCode::Char('v') | KeyCode::Char('V') => {
            if view.task.is_none() {
                execute_action(4, config, view);
            }
        }
        KeyCode::Enter => execute_action(view.selected, config, view),
        _ => {}
    }
    Ok(false)
}

fn request_exit(view: &mut ViewState) -> Result<bool> {
    if view.task.is_none() {
        Ok(true)
    } else {
        view.message = "请等待当前操作完成后再退出".to_owned();
        Ok(false)
    }
}

fn execute_action(index: usize, config: &AppConfig, view: &mut ViewState) {
    if view.task.is_some() {
        return;
    }
    if index >= 7 {
        copy_selected_value(index, config, &mut view.message);
        return;
    }
    view.message = action_progress(index).to_owned();
    view.task = Some(tokio::spawn(run_action(action_for(index), config.clone())));
}

fn action_progress(index: usize) -> &'static str {
    match index {
        0 => "正在启动代理…",
        1 => "正在停止代理…",
        2 => "正在重启代理…",
        3 => "正在更新开机自启动…",
        4 => "正在更新静默启动设置…",
        5 => "正在检查代理状态…",
        _ => "正在测试上游连接…",
    }
}

fn handle_click(
    column: u16,
    row: u16,
    area: ratatui::layout::Rect,
    config: &AppConfig,
    view: &mut ViewState,
    list_state: &mut ListState,
) -> Result<()> {
    let Some(layout) = layout_areas(area) else {
        return Ok(());
    };
    if layout[1].contains((column, row).into()) {
        let visible_row = row.saturating_sub(layout[1].y + 1) as usize;
        let row_index = list_state.offset() + visible_row;
        if row_index < MENU_ITEMS.len() {
            view.selected = row_index;
            list_state.select(Some(row_index));
            execute_action(row_index, config, view);
        }
    } else if layout[2].contains((column, row).into()) {
        if let Some(field_index) = hit_test_copy_button(area, column, row, config) {
            copy_selected_value(field_index, config, &mut view.message);
        }
    }
    Ok(())
}

fn copy_field(label: &str, value: &str, message: &mut String) {
    #[cfg(windows)]
    {
        *message = match crate::windows_clipboard::copy_text(value) {
            Ok(()) => format!("已复制{label}：{value}"),
            Err(error) => format!("复制失败：{error}。也可以选中后按 Ctrl+C。"),
        };
    }
    #[cfg(not(windows))]
    {
        let _ = value;
        *message = format!("复制{label}暂仅支持 Windows");
    }
}

fn copy_selected_value(index: usize, config: &AppConfig, message: &mut String) {
    match index {
        7 => copy_field("模型", &config.model, message),
        8 => copy_field(
            "Base URL",
            &format!("http://127.0.0.1:{}/v1", config.port),
            message,
        ),
        _ => copy_field("API Key", "index", message),
    }
}

fn connection_row(row: usize) -> Option<usize> {
    match row {
        0 => Some(7),
        1 => Some(8),
        2 => Some(9),
        _ => None,
    }
}

fn hit_test_copy_button(
    area: ratatui::layout::Rect,
    column: u16,
    row: u16,
    config: &AppConfig,
) -> Option<usize> {
    let layout = layout_areas(area)?;
    if !layout[2].contains((column, row).into()) {
        return None;
    }
    let row_index = row.saturating_sub(layout[2].y + 1) as usize;
    let field_index = connection_row(row_index)?;
    let (label, value, shortcut) = connection_value(field_index, config);
    let prefix_width = Span::raw(format!("{label}  ")).width()
        + Span::raw(value).width()
        + Span::raw("  ").width();
    let button = match shortcut {
        0 => "[复制] [0]",
        8 => "[复制] [8]",
        _ => "[复制] [9]",
    };
    let button_start = layout[2].x + 1 + prefix_width as u16;
    let button_end = button_start + Span::raw(button).width() as u16;
    (column >= button_start && column < button_end).then_some(field_index)
}

fn connection_value(index: usize, config: &AppConfig) -> (&'static str, String, u8) {
    match index {
        7 => ("模型", config.model.clone(), 8),
        8 => (
            "Base URL",
            format!("http://127.0.0.1:{}/v1", config.port),
            9,
        ),
        _ => ("API Key", "index".to_owned(), 0),
    }
}

fn action_for(index: usize) -> Action {
    match index {
        0 => Action::Start,
        1 => Action::Stop,
        2 => Action::Restart,
        3 => Action::ToggleAutostart,
        4 => Action::ToggleSilent,
        5 => Action::Status,
        _ => Action::Test,
    }
}

fn status_label(enabled: bool) -> &'static str {
    if enabled {
        "已开启"
    } else {
        "已关闭"
    }
}

#[cfg(test)]
mod tests {
    use super::{connection_row, hit_test_copy_button, layout_areas};
    use crate::config::AppConfig;
    use ratatui::layout::Rect;
    use ratatui::text::Span;

    #[test]
    fn compact_layout_fits_typical_console_height() {
        let areas = layout_areas(Rect::new(0, 0, 100, 24)).unwrap();
        assert_eq!(areas[0].height, 3);
        assert_eq!(areas[2].height, 6);
        assert_eq!(areas[3].height, 3);
        assert!(areas[1].height >= 8);
    }

    #[test]
    fn narrow_terminal_reports_that_more_height_is_needed() {
        assert!(layout_areas(Rect::new(0, 0, 80, 19)).is_none());
    }

    #[test]
    fn copy_hit_testing_matches_rendered_button_positions() {
        let config = AppConfig::default();
        let area = Rect::new(0, 0, 100, 24);
        let layout = layout_areas(area).unwrap();
        let row_y = layout[2].y + 1;
        let model_button = 1 + Span::raw("模型  Index-Translate-35B-A3B  ").width() as u16;
        assert_eq!(
            hit_test_copy_button(area, model_button, row_y, &config),
            Some(7)
        );
        assert_eq!(hit_test_copy_button(area, 90, row_y, &config), None);
        assert_eq!(connection_row(2), Some(9));
    }
}

async fn run_action(action: Action, config: AppConfig) -> Result<String> {
    match action {
        Action::Start => {
            lifecycle::start_background_silent(&config).await?;
            Ok(format!("代理已启动，监听端口 {}。", config.port))
        }
        Action::Stop => {
            lifecycle::stop_silent(&config).await?;
            Ok("代理已停止。".to_owned())
        }
        Action::Restart => {
            lifecycle::stop_silent(&config).await?;
            lifecycle::start_background_silent(&config).await?;
            Ok(format!("代理已重启，监听端口 {}。", config.port))
        }
        Action::ToggleAutostart => {
            let enabled = lifecycle::toggle_autostart_enabled(&config).await?;
            Ok(if enabled {
                "开机自启动已开启，代理已启动。".to_owned()
            } else {
                "开机自启动已关闭，代理已停止。".to_owned()
            })
        }
        Action::ToggleSilent => {
            let silent = lifecycle::toggle_autostart_silent(&config).await?;
            Ok(if silent {
                "静默启动已开启，开机时不会显示命令行窗口。".to_owned()
            } else {
                "静默启动已关闭，开机时将显示命令行窗口。".to_owned()
            })
        }
        Action::Status => {
            lifecycle::status_silent(&config).await?;
            Ok(format!("代理运行正常：127.0.0.1:{}", config.port))
        }
        Action::Test => {
            upstream::self_test_silent(&config).await?;
            Ok("上游连接测试通过。".to_owned())
        }
    }
}
