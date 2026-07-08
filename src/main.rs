use std::{
    env, fs,
    io::{self, Stdout},
    path::PathBuf,
    process::Command,
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{
        Block, Borders, List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation,
        ScrollbarState, Wrap,
    },
};

const RESOURCE_REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const DEFAULT_TOPIC_INTERVAL: Duration = Duration::from_millis(1000);
const MIN_TOPIC_INTERVAL: Duration = Duration::from_millis(200);
const MAX_TOPIC_INTERVAL: Duration = Duration::from_secs(10);

fn main() -> Result<()> {
    let mut terminal = setup_terminal()?;
    let app_result = App::new().run(&mut terminal);
    restore_terminal(&mut terminal)?;
    app_result
}

fn setup_terminal() -> Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode().context("enable raw mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen).context("enter alternate screen")?;
    Terminal::new(CrosstermBackend::new(stdout)).context("create terminal")
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
    disable_raw_mode().context("disable raw mode")?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen).context("leave alternate screen")?;
    terminal.show_cursor().context("show cursor")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResourceKind {
    Node,
    Topic,
    Service,
    Action,
}

impl ResourceKind {
    const ALL: [Self; 4] = [Self::Node, Self::Topic, Self::Service, Self::Action];

    fn title(self) -> &'static str {
        match self {
            Self::Node => "Nodes",
            Self::Topic => "Topics",
            Self::Service => "Services",
            Self::Action => "Actions",
        }
    }

    fn ros2_noun(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Topic => "topic",
            Self::Service => "service",
            Self::Action => "action",
        }
    }

    fn from_str(value: &str) -> Option<Self> {
        match value {
            "node" => Some(Self::Node),
            "topic" => Some(Self::Topic),
            "service" => Some(Self::Service),
            "action" => Some(Self::Action),
            _ => None,
        }
    }
}

enum Ros2Response {
    List {
        kind: ResourceKind,
        result: std::result::Result<Vec<String>, String>,
    },
    Info {
        kind: ResourceKind,
        name: String,
        result: std::result::Result<String, String>,
    },
    TopicEcho {
        topic: String,
        result: std::result::Result<String, String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FocusPane {
    Resources,
    Info,
    Topic,
}

impl FocusPane {
    fn as_str(self) -> &'static str {
        match self {
            Self::Resources => "resources",
            Self::Info => "info",
            Self::Topic => "topic",
        }
    }

    fn from_str(value: &str) -> Option<Self> {
        match value {
            "resources" => Some(Self::Resources),
            "info" => Some(Self::Info),
            "topic" => Some(Self::Topic),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
struct SavedState {
    kind: Option<ResourceKind>,
    resource: Option<String>,
    focus: Option<FocusPane>,
}

struct App {
    tx: Sender<Ros2Response>,
    rx: Receiver<Ros2Response>,
    focus: FocusPane,
    fullscreen: Option<FocusPane>,
    resource_tab: usize,
    selected: [usize; 4],
    resources: [Vec<String>; 4],
    info_text: String,
    topic_text: String,
    info_scroll: u16,
    topic_scroll: u16,
    topic_interval: Duration,
    last_resource_refresh: Instant,
    last_topic_refresh: Instant,
    pending_lists: [bool; 4],
    resource_lists_seen: [bool; 4],
    pending_info: Option<(ResourceKind, String)>,
    pending_topic: bool,
    restore_target: Option<(ResourceKind, String)>,
    restored: bool,
    search_input: bool,
    search_pattern: String,
    status: String,
    running: bool,
}

impl App {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let saved = load_state();
        let mut app = Self {
            tx,
            rx,
            focus: saved.focus.unwrap_or(FocusPane::Resources),
            fullscreen: None,
            resource_tab: 0,
            selected: [0; 4],
            resources: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            info_text: String::from("Press r to refresh ROS 2 resources."),
            topic_text: String::from("Select a topic to see the latest message here."),
            info_scroll: 0,
            topic_scroll: 0,
            topic_interval: DEFAULT_TOPIC_INTERVAL,
            last_resource_refresh: Instant::now() - RESOURCE_REFRESH_INTERVAL,
            last_topic_refresh: Instant::now() - DEFAULT_TOPIC_INTERVAL,
            pending_lists: [false; 4],
            resource_lists_seen: [false; 4],
            pending_info: None,
            pending_topic: false,
            restore_target: saved.kind.zip(saved.resource),
            restored: false,
            search_input: false,
            search_pattern: String::new(),
            status: String::from(
                "q quit | / search | n/N next/prev | o fullscreen | C-hjkl focus | H/L tab",
            ),
            running: true,
        };
        if let Some((kind, _)) = &app.restore_target {
            app.resource_tab = *kind as usize;
        }
        app.refresh_resources();
        app
    }

    fn run(&mut self, terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
        while self.running {
            self.tick();
            terminal.draw(|frame| self.draw(frame))?;

            if event::poll(Duration::from_millis(100)).context("poll terminal events")? {
                if let Event::Key(key) = event::read().context("read terminal event")? {
                    self.handle_key(key);
                }
            }
        }

        self.save_state();
        Ok(())
    }

    fn tick(&mut self) {
        self.drain_responses();

        let now = Instant::now();
        if now.duration_since(self.last_resource_refresh) >= RESOURCE_REFRESH_INTERVAL {
            self.refresh_resources();
        }

        if self.current_kind() == ResourceKind::Topic
            && now.duration_since(self.last_topic_refresh) >= self.topic_interval
        {
            self.refresh_topic_message();
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if self.search_input {
            self.handle_search_key(key);
            return;
        }

        if self.fullscreen.is_some() {
            self.handle_fullscreen_key(key);
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('h') | KeyCode::Backspace => self.move_focus_left(),
                KeyCode::Char('j') => self.move_focus_down(),
                KeyCode::Char('k') => self.move_focus_up(),
                KeyCode::Char('l') => self.move_focus_right(),
                KeyCode::Char('d') => self.scroll_active(8),
                KeyCode::Char('u') => self.scroll_active(-8),
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Char('q') => self.running = false,
            KeyCode::Esc => {
                self.search_pattern.clear();
                self.search_input = false;
            }
            KeyCode::Char('/') => self.search_input = true,
            KeyCode::Tab => {
                self.next_tab();
            }
            KeyCode::BackTab => {
                self.previous_tab();
            }
            KeyCode::Char('H') => self.previous_tab(),
            KeyCode::Char('L') => self.next_tab(),
            KeyCode::Up | KeyCode::Char('k') => self.move_or_scroll_up(),
            KeyCode::Down | KeyCode::Char('j') => self.move_or_scroll_down(),
            KeyCode::Enter => {
                if self.has_search_pattern() {
                    self.jump_nearest_search();
                } else {
                    self.info_scroll = 0;
                    self.refresh_info();
                    if self.current_kind() == ResourceKind::Topic {
                        self.refresh_topic_message();
                    }
                }
            }
            KeyCode::Char('n') => self.jump_search(true),
            KeyCode::Char('N') => self.jump_search(false),
            KeyCode::Char('o') => self.fullscreen = Some(self.focus),
            KeyCode::Char('r') => {
                self.refresh_resources();
                self.refresh_info();
                if self.current_kind() == ResourceKind::Topic {
                    self.refresh_topic_message();
                }
            }
            KeyCode::PageUp => self.scroll_active(-8),
            KeyCode::PageDown => self.scroll_active(8),
            KeyCode::Char('+') | KeyCode::Char('=') => self.adjust_topic_interval(-200),
            KeyCode::Char('-') => self.adjust_topic_interval(200),
            _ => {}
        }
    }

    fn handle_fullscreen_key(&mut self, key: KeyEvent) {
        if self.search_input {
            self.handle_search_key(key);
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('d') => self.scroll_active(8),
                KeyCode::Char('u') => self.scroll_active(-8),
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Char('q') => self.fullscreen = None,
            KeyCode::Esc => {
                self.search_pattern.clear();
                self.search_input = false;
            }
            KeyCode::Char('/') => self.search_input = true,
            KeyCode::Char('j') | KeyCode::Down => self.move_or_scroll_down(),
            KeyCode::Char('k') | KeyCode::Up => self.move_or_scroll_up(),
            KeyCode::Enter => self.jump_nearest_search(),
            KeyCode::Char('n') => self.jump_search(true),
            KeyCode::Char('N') => self.jump_search(false),
            KeyCode::PageDown => self.scroll_active(8),
            KeyCode::PageUp => self.scroll_active(-8),
            _ => {}
        }
    }

    fn handle_search_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.search_input = false;
                self.search_pattern.clear();
            }
            KeyCode::Enter => {
                self.search_input = false;
                self.jump_nearest_search();
            }
            KeyCode::Backspace => {
                self.search_pattern.pop();
            }
            KeyCode::Char(ch)
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                self.search_pattern.push(ch);
            }
            _ => {}
        }
    }

    fn draw(&mut self, frame: &mut Frame<'_>) {
        if let Some(pane) = self.fullscreen {
            self.draw_fullscreen(frame, frame.area(), pane);
            return;
        }

        let root = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(0),
                Constraint::Length(1),
            ])
            .split(frame.area());

        self.draw_tabs(frame, root[0]);
        self.draw_body(frame, root[1]);
        self.draw_status(frame, root[2]);
    }

    fn draw_fullscreen(&mut self, frame: &mut Frame<'_>, area: Rect, pane: FocusPane) {
        match pane {
            FocusPane::Resources => self.draw_resource_list(frame, area, false),
            FocusPane::Info => self.draw_info(frame, area, false),
            FocusPane::Topic => self.draw_topic(frame, area, false),
        }
    }

    fn draw_tabs(&self, frame: &mut Frame<'_>, area: Rect) {
        let titles = ResourceKind::ALL
            .iter()
            .enumerate()
            .map(|(index, kind)| {
                let style = if index == self.resource_tab {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Gray)
                };
                Span::styled(format!(" {} ", kind.title()), style)
            })
            .collect::<Vec<_>>();

        let line = Line::from(titles);
        frame.render_widget(
            Paragraph::new(line).block(Block::default().borders(Borders::ALL).title("ros2-viewer")),
            area,
        );
    }

    fn draw_body(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(30), Constraint::Percentage(70)])
            .split(area);

        self.draw_resource_list(frame, columns[0], true);

        let details = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
            .split(columns[1]);

        self.draw_info(frame, details[0], true);
        self.draw_topic(frame, details[1], true);
    }

    fn draw_resource_list(&mut self, frame: &mut Frame<'_>, area: Rect, bordered: bool) {
        let items = self
            .current_resources()
            .iter()
            .map(|item| {
                if self.should_highlight(FocusPane::Resources) {
                    ListItem::new(highlight_line(item, &self.search_pattern))
                } else {
                    ListItem::new(item.as_str())
                }
            })
            .collect::<Vec<_>>();

        let mut state = ListState::default();
        if !items.is_empty() {
            state.select(Some(self.selected[self.resource_tab].min(items.len() - 1)));
        }

        let title = self.focus_title(self.current_kind().title(), FocusPane::Resources);
        let list = List::new(items)
            .block(self.block(title, FocusPane::Resources, bordered))
            .highlight_style(
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("> ");

        frame.render_stateful_widget(list, area, &mut state);
        self.draw_scrollbar(
            frame,
            area,
            bordered,
            self.current_resources().len(),
            self.selected[self.resource_tab],
        );
    }

    fn draw_info(&mut self, frame: &mut Frame<'_>, area: Rect, bordered: bool) {
        self.info_scroll = clamp_scroll(self.info_scroll, &self.info_text, area, bordered);
        let title = self.focus_title(self.info_title(), FocusPane::Info);
        let content = if self.should_highlight(FocusPane::Info) {
            Text::from(highlight_text(&self.info_text, &self.search_pattern))
        } else {
            Text::from(self.info_text.as_str())
        };
        let paragraph = Paragraph::new(content)
            .block(self.block(title, FocusPane::Info, bordered))
            .wrap(Wrap { trim: false })
            .scroll((self.info_scroll, 0));

        frame.render_widget(paragraph, area);
        self.draw_scrollbar(
            frame,
            area,
            bordered,
            self.info_text.lines().count(),
            self.info_scroll as usize,
        );
    }

    fn draw_topic(&mut self, frame: &mut Frame<'_>, area: Rect, bordered: bool) {
        self.topic_scroll = clamp_scroll(self.topic_scroll, &self.topic_text, area, bordered);
        let title = self.focus_title(
            format!(
                "{}Topic echo every {} ms",
                if self.pending_topic { "⟳ " } else { "" },
                self.topic_interval.as_millis()
            ),
            FocusPane::Topic,
        );
        let content = if self.should_highlight(FocusPane::Topic) {
            Text::from(highlight_text(&self.topic_text, &self.search_pattern))
        } else {
            Text::from(self.topic_text.as_str())
        };
        let paragraph = Paragraph::new(content)
            .block(self.block(title, FocusPane::Topic, bordered))
            .wrap(Wrap { trim: false })
            .scroll((self.topic_scroll, 0));

        frame.render_widget(paragraph, area);
        self.draw_scrollbar(
            frame,
            area,
            bordered,
            self.topic_text.lines().count(),
            self.topic_scroll as usize,
        );
    }

    fn block(&self, title: String, pane: FocusPane, bordered: bool) -> Block<'_> {
        if !bordered {
            return Block::default();
        }

        let block = Block::default().title(title);
        let style = if self.focus == pane {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        };

        block.borders(Borders::ALL).border_style(style)
    }

    fn focus_title(&self, title: impl Into<String>, pane: FocusPane) -> String {
        let title = title.into();
        if self.focus == pane {
            format!("▸ {title}")
        } else {
            title
        }
    }

    fn info_title(&self) -> String {
        let mut title = selected_title(self.current_kind(), self.current_resource());
        if let (Some(name), Some((kind, pending_name))) =
            (self.current_resource(), self.pending_info.as_ref())
        {
            if *kind == self.current_kind() && pending_name == name {
                title = format!("⟳ {title}");
            }
        }
        title
    }

    fn draw_scrollbar(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        bordered: bool,
        content_len: usize,
        position: usize,
    ) {
        if content_len == 0 || area.height < 2 {
            return;
        }

        let vertical_margin = if bordered { 1 } else { 0 };
        let scrollbar_area = area.inner(Margin {
            vertical: vertical_margin,
            horizontal: 0,
        });

        if scrollbar_area.height == 0 {
            return;
        }

        let mut state = ScrollbarState::new(content_len).position(position);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .thumb_style(Style::default().fg(Color::Yellow))
            .track_style(Style::default().fg(Color::DarkGray));

        frame.render_stateful_widget(scrollbar, scrollbar_area, &mut state);
    }

    fn draw_status(&self, frame: &mut Frame<'_>, area: Rect) {
        let status = if self.search_input {
            format!("/{}", self.search_pattern)
        } else if self.has_search_pattern() {
            format!(
                "/{} | n/N next/prev | Esc clear | {}",
                self.search_pattern, self.status
            )
        } else {
            self.status.clone()
        };
        frame.render_widget(Paragraph::new(status), area);
    }

    fn refresh_resources(&mut self) {
        for (index, kind) in ResourceKind::ALL.iter().enumerate() {
            if !self.pending_lists[index] {
                self.pending_lists[index] = true;
                let tx = self.tx.clone();
                let kind = *kind;
                thread::spawn(move || {
                    let result = ros2_lines(&[kind.ros2_noun(), "list"], 2)
                        .map_err(|error| format!("ros2 {} list failed: {error}", kind.ros2_noun()));
                    let _ = tx.send(Ros2Response::List { kind, result });
                });
            }
        }
        self.last_resource_refresh = Instant::now();
    }

    fn refresh_info(&mut self) {
        let Some(name) = self.current_resource() else {
            self.info_text = format!("No {} found.", self.current_kind().title().to_lowercase());
            self.pending_info = None;
            return;
        };

        let kind = self.current_kind();
        let name = name.to_owned();
        self.pending_info = Some((kind, name.clone()));

        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = match kind {
                ResourceKind::Node => ros2_text(&["node", "info", &name], 3),
                ResourceKind::Topic => ros2_text(&["topic", "info", &name], 3),
                ResourceKind::Service => service_info(&name),
                ResourceKind::Action => ros2_text(&["action", "info", &name], 3),
            }
            .map_err(|error| format!("{error}"));

            let _ = tx.send(Ros2Response::Info { kind, name, result });
        });
    }

    fn refresh_topic_message(&mut self) {
        if self.pending_topic {
            return;
        }

        self.last_topic_refresh = Instant::now();

        if self.current_kind() != ResourceKind::Topic {
            return;
        }

        let Some(name) = self.current_resource() else {
            self.topic_text = String::from("No topic selected.");
            return;
        };
        let topic = name.to_owned();

        self.pending_topic = true;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = ros2_text(&["topic", "echo", &topic, "--once"], 3)
                .map_err(|error| format!("Failed to echo topic:\n{error}"));
            let _ = tx.send(Ros2Response::TopicEcho { topic, result });
        });
    }

    fn drain_responses(&mut self) {
        while let Ok(response) = self.rx.try_recv() {
            match response {
                Ros2Response::List { kind, result } => {
                    let index = kind as usize;
                    self.pending_lists[index] = false;
                    self.resource_lists_seen[index] = true;
                    match result {
                        Ok(lines) => {
                            let before = self.resources[index]
                                .get(self.selected[index])
                                .map(String::as_str)
                                .map(ToOwned::to_owned);
                            self.resources[index] = lines;
                            self.selected[index] =
                                clamp_index(self.selected[index], self.resources[index].len());
                            let after = self.resources[index]
                                .get(self.selected[index])
                                .map(String::as_str)
                                .map(ToOwned::to_owned);
                            if index == self.resource_tab && before != after {
                                self.refresh_info();
                            }
                        }
                        Err(error) => {
                            self.resources[index].clear();
                            self.selected[index] = 0;
                            self.status = error;
                        }
                    }
                    self.try_restore_selection();
                }
                Ros2Response::Info { kind, name, result } => {
                    if self.pending_info.as_ref() == Some(&(kind, name.clone())) {
                        self.pending_info = None;
                    }
                    if self.current_kind() == kind && self.current_resource() == Some(name.as_str())
                    {
                        match result {
                            Ok(text) if !text.trim().is_empty() => self.info_text = text,
                            Ok(_) => self.info_text = String::from("No info returned by ros2."),
                            Err(error) => self.info_text = format!("Failed to read info:\n{error}"),
                        }
                    }
                }
                Ros2Response::TopicEcho { topic, result } => {
                    self.pending_topic = false;
                    if self.current_kind() == ResourceKind::Topic
                        && self.current_resource() == Some(topic.as_str())
                    {
                        match result {
                            Ok(text) if !text.trim().is_empty() => {
                                self.topic_text = abbreviate_byte_data(&text);
                            }
                            Ok(_) => {
                                self.topic_text =
                                    String::from("No message received before timeout.")
                            }
                            Err(error) => self.topic_text = error,
                        }
                    }
                }
            }
        }
    }

    fn try_restore_selection(&mut self) {
        if self.restored {
            return;
        }

        if self.resource_lists_seen.iter().any(|seen| !seen) {
            return;
        }

        let Some((kind, resource)) = self.restore_target.as_ref() else {
            self.restored = true;
            self.refresh_info();
            return;
        };

        let index = *kind as usize;
        self.resource_tab = index;
        if let Some(position) = self.resources[index]
            .iter()
            .position(|item| item == resource)
        {
            self.selected[index] = position;
        } else {
            self.selected[index] = clamp_index(self.selected[index], self.resources[index].len());
        }

        self.restored = true;
        self.info_scroll = 0;
        self.topic_scroll = 0;
        self.refresh_info();
        if self.current_kind() == ResourceKind::Topic {
            self.refresh_topic_message();
        }
    }

    fn next_tab(&mut self) {
        self.resource_tab = (self.resource_tab + 1) % ResourceKind::ALL.len();
        self.info_scroll = 0;
        self.refresh_info();
    }

    fn previous_tab(&mut self) {
        self.resource_tab =
            (self.resource_tab + ResourceKind::ALL.len() - 1) % ResourceKind::ALL.len();
        self.info_scroll = 0;
        self.refresh_info();
    }

    fn move_or_scroll_up(&mut self) {
        match self.focus {
            FocusPane::Resources => self.select_previous_resource(),
            FocusPane::Info | FocusPane::Topic => self.scroll_active(-1),
        }
    }

    fn move_or_scroll_down(&mut self) {
        match self.focus {
            FocusPane::Resources => self.select_next_resource(),
            FocusPane::Info | FocusPane::Topic => self.scroll_active(1),
        }
    }

    fn select_previous_resource(&mut self) {
        let selected = &mut self.selected[self.resource_tab];
        let before = *selected;
        *selected = selected.saturating_sub(1);
        if *selected != before {
            self.info_scroll = 0;
            self.refresh_info();
        }
    }

    fn select_next_resource(&mut self) {
        let len = self.current_resources().len();
        if len == 0 {
            return;
        }

        let before = self.selected[self.resource_tab];
        self.selected[self.resource_tab] = (self.selected[self.resource_tab] + 1).min(len - 1);
        if self.selected[self.resource_tab] != before {
            self.info_scroll = 0;
            self.refresh_info();
        }
    }

    fn move_focus_left(&mut self) {
        if matches!(self.focus, FocusPane::Info | FocusPane::Topic) {
            self.focus = FocusPane::Resources;
        }
    }

    fn move_focus_right(&mut self) {
        if self.focus == FocusPane::Resources {
            self.focus = FocusPane::Info;
        }
    }

    fn move_focus_up(&mut self) {
        if self.focus == FocusPane::Topic {
            self.focus = FocusPane::Info;
        }
    }

    fn move_focus_down(&mut self) {
        match self.focus {
            FocusPane::Resources => self.focus = FocusPane::Info,
            FocusPane::Info => self.focus = FocusPane::Topic,
            FocusPane::Topic => {}
        }
    }

    fn scroll_active(&mut self, delta: i16) {
        let scroll = match self.focus {
            FocusPane::Resources => return,
            FocusPane::Info => &mut self.info_scroll,
            FocusPane::Topic => &mut self.topic_scroll,
        };

        if delta.is_negative() {
            *scroll = scroll.saturating_sub(delta.unsigned_abs());
        } else {
            *scroll = scroll.saturating_add(delta as u16);
        }
    }

    fn has_search_pattern(&self) -> bool {
        !self.search_pattern.is_empty()
    }

    fn should_highlight(&self, pane: FocusPane) -> bool {
        self.focus == pane && self.has_search_pattern()
    }

    fn jump_search(&mut self, forward: bool) {
        if !self.has_search_pattern() {
            return;
        }

        match self.focus {
            FocusPane::Resources => self.jump_resource_search(forward),
            FocusPane::Info => {
                if let Some(line) = next_text_match_line(
                    &self.info_text,
                    &self.search_pattern,
                    self.info_scroll as usize,
                    forward,
                ) {
                    self.info_scroll = line as u16;
                }
            }
            FocusPane::Topic => {
                if let Some(line) = next_text_match_line(
                    &self.topic_text,
                    &self.search_pattern,
                    self.topic_scroll as usize,
                    forward,
                ) {
                    self.topic_scroll = line as u16;
                }
            }
        }
    }

    fn jump_nearest_search(&mut self) {
        if !self.has_search_pattern() {
            return;
        }

        match self.focus {
            FocusPane::Resources => {
                let resources = self.current_resources();
                if let Some(index) = nearest_index_match(
                    resources,
                    &self.search_pattern,
                    self.selected[self.resource_tab],
                ) {
                    self.selected[self.resource_tab] = index;
                    self.info_scroll = 0;
                    self.refresh_info();
                }
            }
            FocusPane::Info => {
                if let Some(line) = nearest_text_match_line(
                    &self.info_text,
                    &self.search_pattern,
                    self.info_scroll as usize,
                ) {
                    self.info_scroll = line as u16;
                }
            }
            FocusPane::Topic => {
                if let Some(line) = nearest_text_match_line(
                    &self.topic_text,
                    &self.search_pattern,
                    self.topic_scroll as usize,
                ) {
                    self.topic_scroll = line as u16;
                }
            }
        }
    }

    fn jump_resource_search(&mut self, forward: bool) {
        let resources = self.current_resources();
        if resources.is_empty() {
            return;
        }

        let current = self.selected[self.resource_tab].min(resources.len() - 1);
        let next = next_index_match(resources, &self.search_pattern, current, forward);
        if let Some(index) = next {
            self.selected[self.resource_tab] = index;
            self.info_scroll = 0;
            self.refresh_info();
        }
    }

    fn adjust_topic_interval(&mut self, delta_ms: i64) {
        let current = self.topic_interval.as_millis() as i64;
        let next = (current + delta_ms).clamp(
            MIN_TOPIC_INTERVAL.as_millis() as i64,
            MAX_TOPIC_INTERVAL.as_millis() as i64,
        ) as u64;
        self.topic_interval = Duration::from_millis(next);
    }

    fn current_kind(&self) -> ResourceKind {
        ResourceKind::ALL[self.resource_tab]
    }

    fn current_resources(&self) -> &[String] {
        &self.resources[self.resource_tab]
    }

    fn current_resource(&self) -> Option<&str> {
        self.current_resources()
            .get(self.selected[self.resource_tab])
            .map(String::as_str)
    }

    fn save_state(&self) {
        let Some(path) = state_path() else {
            return;
        };
        let Some(resource) = self.current_resource() else {
            return;
        };

        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }

        let content = format!(
            "kind={}\nresource={}\nfocus={}\n",
            self.current_kind().ros2_noun(),
            resource,
            self.focus.as_str()
        );
        let _ = fs::write(path, content);
    }
}

fn service_info(name: &str) -> Result<String> {
    match ros2_text(&["service", "info", name], 3) {
        Ok(text) => Ok(text),
        Err(info_error) => match ros2_text(&["service", "type", name], 3) {
            Ok(service_type) => Ok(format!(
                "Type:\n{}\n\nNote: `ros2 service info` is unavailable in this ROS 2 environment.",
                service_type.trim()
            )),
            Err(type_error) => Err(anyhow::anyhow!(
                "`ros2 service info` failed: {info_error}\n`ros2 service type` failed: {type_error}"
            )),
        },
    }
}

fn state_path() -> Option<PathBuf> {
    if let Ok(config_home) = env::var("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(config_home).join("ros2-viewer/state"));
    }

    env::var("HOME")
        .ok()
        .map(|home| PathBuf::from(home).join(".config/ros2-viewer/state"))
}

fn load_state() -> SavedState {
    let Some(path) = state_path() else {
        return SavedState::default();
    };

    let Ok(content) = fs::read_to_string(path) else {
        return SavedState::default();
    };

    let mut state = SavedState::default();
    for line in content.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };

        match key {
            "kind" => state.kind = ResourceKind::from_str(value),
            "resource" if !value.is_empty() => state.resource = Some(value.to_owned()),
            "focus" => state.focus = FocusPane::from_str(value),
            _ => {}
        }
    }

    state
}

fn highlight_text(text: &str, pattern: &str) -> Vec<Line<'static>> {
    text.lines()
        .map(|line| highlight_line(line, pattern))
        .collect()
}

fn highlight_line(line: &str, pattern: &str) -> Line<'static> {
    if pattern.is_empty() {
        return Line::from(line.to_owned());
    }

    let mut spans = Vec::new();
    let mut rest = line;
    while let Some(index) = rest.find(pattern) {
        let (before, matched_and_after) = rest.split_at(index);
        if !before.is_empty() {
            spans.push(Span::raw(before.to_owned()));
        }

        let (matched, after) = matched_and_after.split_at(pattern.len());
        spans.push(Span::styled(
            matched.to_owned(),
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        rest = after;
    }

    if !rest.is_empty() {
        spans.push(Span::raw(rest.to_owned()));
    }

    Line::from(spans)
}

fn next_text_match_line(
    text: &str,
    pattern: &str,
    current_line: usize,
    forward: bool,
) -> Option<usize> {
    let lines = text.lines().collect::<Vec<_>>();
    if lines.is_empty() || pattern.is_empty() {
        return None;
    }

    if forward {
        (1..=lines.len())
            .map(|offset| (current_line + offset) % lines.len())
            .find(|index| lines[*index].contains(pattern))
    } else {
        (1..=lines.len())
            .map(|offset| (current_line + lines.len() - offset) % lines.len())
            .find(|index| lines[*index].contains(pattern))
    }
}

fn nearest_text_match_line(text: &str, pattern: &str, current_line: usize) -> Option<usize> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| line.contains(pattern))
        .min_by_key(|(index, _)| index.abs_diff(current_line))
        .map(|(index, _)| index)
}

fn next_index_match(
    items: &[String],
    pattern: &str,
    current: usize,
    forward: bool,
) -> Option<usize> {
    if items.is_empty() || pattern.is_empty() {
        return None;
    }

    if forward {
        (1..=items.len())
            .map(|offset| (current + offset) % items.len())
            .find(|index| items[*index].contains(pattern))
    } else {
        (1..=items.len())
            .map(|offset| (current + items.len() - offset) % items.len())
            .find(|index| items[*index].contains(pattern))
    }
}

fn nearest_index_match(items: &[String], pattern: &str, current: usize) -> Option<usize> {
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.contains(pattern))
        .min_by_key(|(index, _)| index.abs_diff(current))
        .map(|(index, _)| index)
}

fn ros2_lines(args: &[&str], timeout_secs: u64) -> Result<Vec<String>> {
    Ok(ros2_text(args, timeout_secs)?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

fn ros2_text(args: &[&str], timeout_secs: u64) -> Result<String> {
    let mut command = Command::new("timeout");
    command
        .arg(format!("{timeout_secs}s"))
        .arg("ros2")
        .args(args);

    let output = command
        .output()
        .with_context(|| format!("run ros2 {}", args.join(" ")))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        Err(anyhow::anyhow!(
            "command `ros2 {}` exited with {}\n{}{}",
            args.join(" "),
            output.status,
            stdout,
            stderr
        ))
    }
}

fn abbreviate_byte_data(text: &str) -> String {
    let lines = text.lines().collect::<Vec<_>>();
    let mut output = Vec::with_capacity(lines.len());
    let mut index = 0;

    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("data:") else {
            output.push(line.to_owned());
            index += 1;
            continue;
        };

        let indent = line.len() - trimmed.len();
        let rest = rest.trim();
        if is_inline_byte_array(rest) {
            output.push(format!("{}data: bytes...", " ".repeat(indent)));
            index += 1;
            continue;
        }

        if rest.is_empty() && next_lines_are_byte_list(&lines, index + 1, indent) {
            output.push(format!("{}data: bytes...", " ".repeat(indent)));
            index += 1;
            while index < lines.len() && is_byte_list_item(lines[index], indent) {
                index += 1;
            }
            continue;
        }

        output.push(line.to_owned());
        index += 1;
    }

    let mut abbreviated = output.join("\n");
    if text.ends_with('\n') {
        abbreviated.push('\n');
    }
    abbreviated
}

fn is_inline_byte_array(value: &str) -> bool {
    if !(value.starts_with('[') && value.ends_with(']')) {
        return false;
    }

    let inner = &value[1..value.len().saturating_sub(1)];
    if inner.trim().is_empty() {
        return false;
    }

    inner
        .split(',')
        .all(|item| item.trim().parse::<u8>().is_ok())
}

fn next_lines_are_byte_list(lines: &[&str], start: usize, data_indent: usize) -> bool {
    lines
        .get(start)
        .is_some_and(|line| is_byte_list_item(line, data_indent))
}

fn is_byte_list_item(line: &str, data_indent: usize) -> bool {
    let trimmed = line.trim_start();
    let indent = line.len() - trimmed.len();
    if indent < data_indent {
        return false;
    }

    let Some(value) = trimmed.strip_prefix("- ") else {
        return false;
    };

    value.trim().parse::<u8>().is_ok()
}

fn clamp_index(index: usize, len: usize) -> usize {
    if len == 0 { 0 } else { index.min(len - 1) }
}

fn clamp_scroll(scroll: u16, text: &str, area: Rect, bordered: bool) -> u16 {
    let border_lines = if bordered { 2 } else { 0 };
    let visible_lines = area.height.saturating_sub(border_lines);
    let total_lines = text.lines().count() as u16;
    scroll.min(total_lines.saturating_sub(visible_lines))
}

fn selected_title(kind: ResourceKind, selected: Option<&str>) -> String {
    match selected {
        Some(name) => format!("{} info: {}", kind.ros2_noun(), name),
        None => format!("{} info", kind.ros2_noun()),
    }
}

#[cfg(test)]
mod tests {
    use super::abbreviate_byte_data;

    #[test]
    fn abbreviates_inline_data_byte_array() {
        let input = "header:\n  frame_id: camera\ndata: [0, 12, 255]\nheight: 10\n";

        assert_eq!(
            abbreviate_byte_data(input),
            "header:\n  frame_id: camera\ndata: bytes...\nheight: 10\n"
        );
    }

    #[test]
    fn abbreviates_multiline_data_byte_array() {
        let input = "data:\n- 0\n- 1\n- 255\nencoding: rgb8\n";

        assert_eq!(
            abbreviate_byte_data(input),
            "data: bytes...\nencoding: rgb8\n"
        );
    }

    #[test]
    fn keeps_non_byte_data_arrays() {
        let input = "ranges: [1.0, 2.0]\ndata: [1, 999]\n";

        assert_eq!(abbreviate_byte_data(input), input);
    }
}
