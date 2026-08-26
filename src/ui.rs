//! TUI application: state machine, key handling and rendering.
//!
//! The `App` holds all view state and is fully testable: rendering goes through
//! ratatui's `TestBackend`, key handling takes synthetic `KeyEvent`s, and no
//! terminal initialization happens here (that lives in `main.rs`).

use std::collections::BTreeMap;

use anyhow::Result;
use chrono::TimeZone;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState, Tabs, Wrap};
use ratatui::Frame;

use crate::capture::{self, CaptureReport};
use crate::doctor::{self, Finding, Level};
use crate::history;
use crate::stats;
use crate::store::{Paths, Source, StatsDb, Tool, ToolsFile};
use crate::tool;

/// Selectable timeline windows (days).
pub const WINDOWS: [u32; 5] = [7, 14, 30, 90, 365];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortBy {
    Uses,
    Name,
    Last,
    Source,
}

impl SortBy {
    pub fn label(self) -> &'static str {
        match self {
            SortBy::Uses => "uses",
            SortBy::Name => "name",
            SortBy::Last => "last",
            SortBy::Source => "source",
        }
    }
    pub fn next(self) -> Self {
        match self {
            SortBy::Uses => SortBy::Name,
            SortBy::Name => SortBy::Last,
            SortBy::Last => SortBy::Source,
            SortBy::Source => SortBy::Uses,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    List,
    Detail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Adding,
    Help,
}

/// One row in the tool table.
#[derive(Debug, Clone)]
pub struct RowData {
    pub tool: Tool,
    pub total: u64,
    pub last_used: Option<String>,
    pub spark: Vec<u32>,
}

pub struct App {
    pub paths: Paths,
    pub registry: ToolsFile,
    pub stats: StatsDb,
    pub recent: BTreeMap<String, Vec<(Option<i64>, String)>>,
    pub report: CaptureReport,
    pub health: Vec<Finding>,

    pub view: View,
    pub mode: Mode,
    pub input: String,
    pub rows: Vec<RowData>,
    pub selected: usize,
    pub sort: SortBy,
    pub source_filter: Option<Source>,
    pub host_filter: Option<String>,
    pub hosts: Vec<String>,
    pub detail_tab: usize,
    pub window_days: u32,
    pub scroll: usize,
    pub message: Option<String>,
    pub quit: bool,
    pub table_state: TableState,
}

impl App {
    /// Build the app: run a capture, load state, compute rows and health.
    pub fn new(paths: Paths, force: bool) -> Result<Self> {
        let report = capture::capture_local(&paths, force)?;
        let mut app = Self {
            paths,
            registry: ToolsFile::new(),
            stats: StatsDb::new(),
            recent: BTreeMap::new(),
            report,
            health: Vec::new(),
            view: View::List,
            mode: Mode::Normal,
            input: String::new(),
            rows: Vec::new(),
            selected: 0,
            sort: SortBy::Uses,
            source_filter: None,
            host_filter: None,
            hosts: Vec::new(),
            detail_tab: 0,
            window_days: 30,
            scroll: 0,
            message: None,
            quit: false,
            table_state: TableState::default(),
        };
        app.recent = app.report.recent.clone();
        app.load_data()?;
        app.compute_health();
        Ok(app)
    }

    /// Reload tools/stats/hosts after a capture or registry change.
    pub fn load_data(&mut self) -> Result<()> {
        self.registry = ToolsFile::load(&self.paths.tools_file())?;
        self.stats = StatsDb::load(&self.paths.stats_file())?;
        self.hosts = self.stats.host_ids();
        self.rebuild_rows();
        Ok(())
    }

    /// Re-run capture (e.g. `r` key) and reload.
    pub fn refresh(&mut self, force: bool) -> Result<()> {
        self.report = capture::capture_local(&self.paths, force)?;
        self.recent = self.report.recent.clone();
        self.load_data()?;
        self.compute_health();
        Ok(())
    }

    fn compute_health(&mut self) {
        let mut findings = Vec::new();
        // Config checks from rc files.
        for (shell, cfg) in doctor::read_rc_files(&self.paths.home) {
            match shell {
                "zsh" => findings.extend(doctor::check_zsh(&cfg, true)),
                "bash" => findings.extend(doctor::check_bash(&cfg, true)),
                _ => {}
            }
        }
        // Data-source checks.
        let has_hook = hook_active(&self.paths);
        let has_agent = crate::agent::agent_installed();
        let ts_coverage = self.ts_coverage();
        let now = history::unix_now();
        let last_capture = crate::store::LocalState::load(&self.paths.state_file())
            .ok()
            .and_then(|s| s.last_capture_ts);
        findings.extend(doctor::check_data_sources(
            has_hook,
            has_agent,
            ts_coverage,
            last_capture,
            now,
        ));
        self.health = findings;
    }

    fn ts_coverage(&self) -> f64 {
        let total: u64 = self
            .stats
            .hosts
            .values()
            .map(|h| h.tools.values().map(|t| t.total()).sum::<u64>())
            .sum();
        if total == 0 {
            return 0.0;
        }
        let raw: u64 = self
            .stats
            .hosts
            .values()
            .map(|h| h.tools.values().map(|t| t.raw_count as u64).sum::<u64>())
            .sum();
        1.0 - (raw as f64 / total as f64)
    }

    /// Rebuild the visible rows: merge registry with stats, apply filters and
    /// sorting, clamp selection.
    pub fn rebuild_rows(&mut self) {
        let hosts = self.active_hosts();
        let mut rows: Vec<RowData> = self
            .registry
            .tools
            .iter()
            .filter(|t| t.alias_of.is_none())
            .filter(|t| match self.source_filter {
                None => true,
                Some(s) => t.source == Some(s),
            })
            .map(|t| {
                let total = self.stats.tool_total(&hosts, &t.name);
                let merged = stats::merged_tool(&self.stats, &hosts, &t.name);
                let last_used = merged.and_then(|m| m.last_used);
                let spark = self.spark_for(&t.name, &hosts);
                RowData {
                    tool: t.clone(),
                    total,
                    last_used,
                    spark,
                }
            })
            .collect();
        match self.sort {
            SortBy::Uses => rows.sort_by(|a, b| {
                b.total
                    .cmp(&a.total)
                    .then_with(|| a.tool.name.cmp(&b.tool.name))
            }),
            SortBy::Name => rows.sort_by(|a, b| a.tool.name.cmp(&b.tool.name)),
            SortBy::Last => rows.sort_by(|a, b| b.last_used.cmp(&a.last_used)),
            SortBy::Source => rows.sort_by(|a, b| {
                a.tool
                    .source
                    .map(|s| s.label())
                    .unwrap_or("")
                    .cmp(b.tool.source.map(|s| s.label()).unwrap_or(""))
                    .then_with(|| a.tool.name.cmp(&b.tool.name))
            }),
        }
        self.rows = rows;
        if self.selected >= self.rows.len() {
            self.selected = self.rows.len().saturating_sub(1);
        }
        // Reset the table scroll state so a filtered/sorted view starts at top.
        self.table_state = TableState::default();
    }

    fn spark_for(&self, tool: &str, hosts: &[String]) -> Vec<u32> {
        let series = stats::daily_series(&self.stats, hosts, tool);
        let today = chrono::Local::now().date_naive();
        crate::chart::fill_daily_series(&series, 7, today)
            .into_iter()
            .map(|(_, v)| v)
            .collect()
    }

    /// Host ids matching the current filter (empty = all).
    fn active_hosts(&self) -> Vec<String> {
        match &self.host_filter {
            Some(h) => vec![h.clone()],
            None => Vec::new(),
        }
    }

    pub fn selected_tool(&self) -> Option<&Tool> {
        self.rows.get(self.selected).map(|r| &r.tool)
    }

    // ------------------------------------------------------------------
    // Key handling
    // ------------------------------------------------------------------

    /// Handle one key event. Returns true when the app should quit.
    pub fn handle_key(&mut self, key: crossterm::event::KeyEvent) -> bool {
        use crossterm::event::KeyCode;
        match self.mode {
            Mode::Help => {
                if matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('h') | KeyCode::Enter
                ) {
                    self.mode = Mode::Normal;
                }
                return self.quit;
            }
            Mode::Adding => match key.code {
                KeyCode::Char(c) => self.input.push(c),
                KeyCode::Backspace => {
                    self.input.pop();
                }
                KeyCode::Esc => {
                    self.mode = Mode::Normal;
                    self.input.clear();
                }
                KeyCode::Enter => {
                    let name = self.input.trim().to_string();
                    self.mode = Mode::Normal;
                    self.input.clear();
                    if !name.is_empty() {
                        self.add_tool(&name);
                    }
                }
                _ => {}
            },
            Mode::Normal => {
                if key.code == KeyCode::Char('q') && key.modifiers.is_empty() {
                    self.quit = true;
                    return true;
                }
                match self.view {
                    View::List => self.handle_list_key(key),
                    View::Detail => self.handle_detail_key(key),
                }
            }
        }
        self.quit
    }

    fn handle_list_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::KeyCode;
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.move_selection(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_selection(-1),
            KeyCode::Enter | KeyCode::Right => {
                if !self.rows.is_empty() {
                    self.view = View::Detail;
                    self.detail_tab = 0;
                    self.scroll = 0;
                }
            }
            KeyCode::Char('s') => {
                self.sort = self.sort.next();
                self.rebuild_rows();
            }
            KeyCode::Char('f') => {
                // Cycle through all known sources (Source::ALL is the single
                // extension point for new sources).
                let next = match self.source_filter {
                    None => Source::ALL.first(),
                    Some(cur) => {
                        let idx = Source::ALL.iter().position(|s| *s == cur);
                        idx.and_then(|i| Source::ALL.get(i + 1))
                    }
                };
                self.source_filter = next.copied();
                self.rebuild_rows();
            }
            KeyCode::Char('m') => {
                self.cycle_host_filter();
            }
            KeyCode::Char('r') => {
                let _ = self.refresh(false);
                self.message = Some("rescanned".into());
            }
            KeyCode::Char('n') => {
                self.mode = Mode::Adding;
                self.input.clear();
            }
            KeyCode::Char('d') => {
                if let Some(t) = self.selected_tool() {
                    let name = t.name.clone();
                    let mut reg = self.registry.clone();
                    if tool::remove_tool(&mut reg, &name) {
                        let _ = reg.save(&self.paths.tools_file());
                        let _ = self.load_data();
                        self.message = Some(format!("removed {name}"));
                    }
                }
            }
            KeyCode::Char('h') | KeyCode::Char('?') => {
                self.mode = Mode::Help;
            }
            _ => {}
        }
    }

    fn handle_detail_key(&mut self, key: crossterm::event::KeyEvent) {
        use crossterm::event::KeyCode;
        match key.code {
            KeyCode::Esc | KeyCode::Left => {
                self.view = View::List;
                self.scroll = 0;
            }
            KeyCode::Tab | KeyCode::Right => {
                self.detail_tab = (self.detail_tab + 1) % 4;
                self.scroll = 0;
            }
            KeyCode::Char('1') => self.detail_tab = 0,
            KeyCode::Char('2') => self.detail_tab = 1,
            KeyCode::Char('3') => self.detail_tab = 2,
            KeyCode::Char('4') => self.detail_tab = 3,
            KeyCode::Char('l') => {
                self.detail_tab = (self.detail_tab + 1) % 4;
                self.scroll = 0;
            }
            KeyCode::Char('h') => {
                self.detail_tab = (self.detail_tab + 3) % 4;
                self.scroll = 0;
            }
            KeyCode::Char('[') => {
                let i = WINDOWS
                    .iter()
                    .position(|&w| w == self.window_days)
                    .unwrap_or(2);
                self.window_days = WINDOWS[i.saturating_sub(1)];
            }
            KeyCode::Char(']') => {
                let i = WINDOWS
                    .iter()
                    .position(|&w| w == self.window_days)
                    .unwrap_or(2);
                self.window_days = WINDOWS[(i + 1).min(WINDOWS.len() - 1)];
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.scroll = self.scroll.saturating_add(1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.scroll = self.scroll.saturating_sub(1);
            }
            _ => {}
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let len = self.rows.len() as isize;
        self.selected = ((((self.selected as isize + delta) % len) + len) % len) as usize;
    }

    fn cycle_host_filter(&mut self) {
        if self.hosts.is_empty() {
            self.host_filter = None;
            self.rebuild_rows();
            return;
        }
        let next = match &self.host_filter {
            None => Some(self.hosts[0].clone()),
            Some(cur) => {
                let idx = self.hosts.iter().position(|h| h == cur);
                match idx {
                    Some(i) if i + 1 < self.hosts.len() => Some(self.hosts[i + 1].clone()),
                    _ => None,
                }
            }
        };
        self.host_filter = next;
        self.rebuild_rows();
    }

    /// Add a manual tool (from the input modal), resolving the path via `which`.
    pub fn add_tool(&mut self, name: &str) {
        let resolved = tool::which(name);
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let mut reg = self.registry.clone();
        match tool::add_manual(
            &mut reg,
            name,
            resolved.map(|p| p.to_string_lossy().to_string()),
            None,
            &today,
        ) {
            Ok(()) => {
                if reg.save(&self.paths.tools_file()).is_ok() {
                    self.message = Some(format!("added {name}"));
                    let _ = self.load_data();
                }
            }
            Err(e) => {
                self.message = Some(format!("add failed: {e}"));
            }
        }
    }

    // ------------------------------------------------------------------
    // Rendering
    // ------------------------------------------------------------------

    pub fn render(&mut self, f: &mut Frame) {
        match self.view {
            View::List => self.render_list(f),
            View::Detail => self.render_detail(f),
        }
        match self.mode {
            Mode::Adding => self.render_add_modal(f),
            Mode::Help => self.render_help(f),
            Mode::Normal => {}
        }
    }

    fn render_list(&mut self, f: &mut Frame) {
        let area = f.area();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(3),
                Constraint::Length(1),
            ])
            .split(area);

        // Header: title + health
        let health = self.health_line();
        let header = Paragraph::new(vec![
            Line::from(vec![
                Span::styled(
                    "zusage",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled(health, Style::default().fg(Color::Yellow)),
            ]),
            Line::from(format!(
                "{} tools tracked | {} events captured | host: {}",
                self.rows.len(),
                self.report.events_ingested,
                self.report.hostname,
            )),
        ])
        .block(Block::default().borders(Borders::BOTTOM));
        f.render_widget(header, chunks[0]);

        // Table
        let widths = [
            Constraint::Percentage(20),
            Constraint::Percentage(8),
            Constraint::Percentage(25),
            Constraint::Percentage(10),
            Constraint::Percentage(17),
            Constraint::Percentage(20),
        ];
        let header_cells = ["Name", "Source", "Path", "Uses", "Last used", "7d trend"]
            .iter()
            .map(|h| Cell::from(*h).style(Style::default().add_modifier(Modifier::BOLD)));
        let header_row = Row::new(header_cells).height(1);
        let mut rows: Vec<Row> = Vec::new();
        for r in &self.rows {
            let source = r
                .tool
                .source
                .map(|s| s.label().to_string())
                .unwrap_or_else(|| "-".into());
            let path = r.tool.path.clone().unwrap_or_else(|| "-".into());
            let last = r.last_used.clone().unwrap_or_else(|| "-".into());
            let spark = crate::chart::sparkline(&r.spark, 7);
            let cells = vec![
                Cell::from(r.tool.name.clone()),
                Cell::from(source),
                Cell::from(path),
                Cell::from(fmt_count(r.total)),
                Cell::from(last),
                Cell::from(spark),
            ];
            rows.push(Row::new(cells));
        }
        let selected_style = Style::default()
            .bg(Color::Blue)
            .add_modifier(Modifier::BOLD);
        let table = Table::new(rows, widths)
            .header(header_row)
            .block(Block::default().title(format!(" tools [sort: {}] ", self.sort.label())))
            .row_highlight_style(selected_style)
            .highlight_symbol("> ");
        self.table_state.select(Some(self.selected));
        f.render_stateful_widget(table, chunks[1], &mut self.table_state);

        // Footer
        let mut footer = "j/k move · Enter detail · s sort · f source · m host · r rescan · n add · d remove · h help · q quit".to_string();
        if let Some(msg) = &self.message {
            footer = format!("{msg} | {footer}");
        }
        f.render_widget(
            Paragraph::new(footer).style(Style::default().fg(Color::DarkGray)),
            chunks[2],
        );
    }

    fn health_line(&self) -> String {
        let err = self.health.iter().filter(|x| x.level == Level::Err).count();
        let warn = self
            .health
            .iter()
            .filter(|x| x.level == Level::Warn)
            .count();
        if err > 0 {
            format!("⚠ {err} issue(s) need attention — run `zusage doctor`")
        } else if warn > 0 {
            format!("· {warn} suggestion(s) — `zusage doctor`")
        } else {
            "· healthy".to_string()
        }
    }

    fn render_detail(&mut self, f: &mut Frame) {
        let Some(tool) = self.selected_tool().cloned() else {
            return;
        };
        let hosts = self.active_hosts();
        let merged = stats::merged_tool(&self.stats, &hosts, &tool.name);
        let total = self.stats.tool_total(&hosts, &tool.name);
        let area = f.area();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(5),
                Constraint::Length(3),
                Constraint::Min(4),
                Constraint::Length(1),
            ])
            .split(area);

        // Header
        let host_breakdown = self.host_breakdown(&tool.name);
        let header = Paragraph::new(vec![
            Line::from(vec![
                Span::styled(
                    &tool.name,
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!(
                    "  [{}]  {}",
                    tool.source.map(|s| s.label()).unwrap_or("-"),
                    tool.path.clone().unwrap_or_else(|| "-".into())
                )),
            ]),
            Line::from(format!(
                "total: {}  |  avg/day ({}d): {:.1}  |  peak: {}  |  first: {}  |  last: {}",
                fmt_count(total),
                self.window_days,
                if self.window_days == 0 {
                    0.0
                } else {
                    total as f64 / self.window_days as f64
                },
                peak_day(merged.as_ref()),
                merged
                    .as_ref()
                    .and_then(|m| m.first_seen.clone())
                    .unwrap_or_else(|| "-".into()),
                merged
                    .as_ref()
                    .and_then(|m| m.last_used.clone())
                    .unwrap_or_else(|| "-".into()),
            )),
            Line::from(format!("hosts: {host_breakdown}")),
        ]);
        f.render_widget(
            header.block(Block::default().borders(Borders::BOTTOM)),
            chunks[0],
        );

        // Tabs
        let titles: Vec<Line> = ["timeline", "hourly", "weekday", "recent"]
            .iter()
            .map(|t| Line::from(*t))
            .collect();
        let tabs = Tabs::new(titles)
            .select(self.detail_tab)
            .block(Block::default().borders(Borders::BOTTOM))
            .highlight_style(
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            );
        f.render_widget(tabs, chunks[1]);

        // Body
        match self.detail_tab {
            0 => self.render_timeline(f, &tool.name, &hosts, chunks[2]),
            1 => self.render_hourly(f, &tool.name, &hosts, chunks[2]),
            2 => self.render_weekday(f, &tool.name, &hosts, chunks[2]),
            _ => self.render_recent(f, &tool.name, chunks[2]),
        }

        f.render_widget(
            Paragraph::new(format!(
                "Esc back · Tab/1-4 tabs · [ ] window ({}d) · j/k scroll · q quit",
                self.window_days
            ))
            .style(Style::default().fg(Color::DarkGray)),
            chunks[3],
        );
    }

    fn host_breakdown(&self, tool: &str) -> String {
        let mut parts = Vec::new();
        for id in &self.hosts {
            let n = self.stats.tool_total(std::slice::from_ref(id), tool);
            if n > 0 {
                parts.push(format!("{}: {}", self.stats.host_label(id), n));
            }
        }
        if parts.is_empty() {
            "-".to_string()
        } else {
            parts.join("  ")
        }
    }

    fn render_timeline(&self, f: &mut Frame, tool: &str, hosts: &[String], area: Rect) {
        let series = stats::daily_series(&self.stats, hosts, tool);
        let today = chrono::Local::now().date_naive();
        let filled = crate::chart::fill_daily_series(&series, self.window_days, today);
        let rows: Vec<(String, u32)> = filled
            .into_iter()
            .map(|(d, v)| (crate::chart::short_date(&d), v))
            .collect();
        self.render_distribution(
            f,
            area,
            format!(" daily usage (last {} days) ", self.window_days),
            Color::Cyan,
            rows,
        );
    }

    fn render_hourly(&self, f: &mut Frame, tool: &str, hosts: &[String], area: Rect) {
        let hours = stats::hour_series(&self.stats, hosts, tool);
        let rows: Vec<(String, u32)> = hours
            .iter()
            .enumerate()
            .map(|(h, &v)| (format!("{h:02}:00"), v))
            .collect();
        self.render_distribution(
            f,
            area,
            " hour-of-day distribution ".to_string(),
            Color::Magenta,
            rows,
        );
    }

    fn render_weekday(&self, f: &mut Frame, tool: &str, hosts: &[String], area: Rect) {
        let days = stats::weekday_series(&self.stats, hosts, tool);
        let names = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
        let rows: Vec<(String, u32)> = days
            .iter()
            .enumerate()
            .map(|(i, &v)| (names[i].to_string(), v))
            .collect();
        self.render_distribution(
            f,
            area,
            " day-of-week distribution ".to_string(),
            Color::Yellow,
            rows,
        );
    }

    /// Render a `label | uses | bar` table. `scroll` picks the visible window.
    fn render_distribution(
        &self,
        f: &mut Frame,
        area: Rect,
        title: String,
        color: Color,
        rows: Vec<(String, u32)>,
    ) {
        let empty = rows.iter().all(|(_, v)| *v == 0);
        if empty {
            f.render_widget(
                Paragraph::new(
                    "no timestamped data yet — install the hook (`zusage hook install`)",
                )
                .block(Block::bordered().title(title)),
                area,
            );
            return;
        }
        let max = rows.iter().map(|(_, v)| *v).max().unwrap_or(1).max(1);
        let bar_width = area.width.saturating_sub(22).max(4) as usize;
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let header = Row::new(vec![
            Cell::from("when").style(bold),
            Cell::from("uses").style(bold),
            Cell::from("trend").style(bold),
        ]);
        let visible = area.height.saturating_sub(3) as usize; // border + header
        let table_rows: Vec<Row> = rows
            .iter()
            .skip(self.scroll)
            .take(visible)
            .map(|(label, v)| {
                Row::new(vec![
                    Cell::from(label.clone()),
                    Cell::from(v.to_string()),
                    Cell::from(Span::styled(
                        crate::chart::bar(*v, max, bar_width),
                        Style::default().fg(color),
                    )),
                ])
            })
            .collect();
        let widths = [
            Constraint::Length(10),
            Constraint::Length(6),
            Constraint::Min(4),
        ];
        let table = Table::new(table_rows, widths)
            .header(header)
            .block(Block::bordered().title(title));
        f.render_widget(table, area);
    }

    fn render_recent(&self, f: &mut Frame, tool: &str, area: Rect) {
        let mut items: Vec<(Option<i64>, String)> = self
            .recent
            .get(tool)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .rev()
            .collect();
        if items.is_empty() {
            if let Some(m) = stats::merged_tool(&self.stats, &self.active_hosts(), tool) {
                let top = stats::top_raw_cmds(&m, 20);
                items = top
                    .into_iter()
                    .map(|(c, n)| (None, format!("{c}  (x{n})")))
                    .collect();
            }
        }
        if items.is_empty() {
            f.render_widget(
                Paragraph::new("No recent commands yet — install the hook (`zusage hook install`) for real-time capture.")
                    .block(Block::bordered().title(" recent ")),
                area,
            );
            return;
        }
        let visible: Vec<(Option<i64>, String)> = items
            .iter()
            .skip(self.scroll.min(items.len().saturating_sub(1)))
            .take(30)
            .cloned()
            .collect();
        let rows: Vec<Row> = visible
            .iter()
            .map(|(ts, cmd)| {
                let when = ts.map(fmt_ts).unwrap_or_else(|| "~".to_string());
                Row::new(vec![Cell::from(when), Cell::from(cmd.clone())])
            })
            .collect();
        let widths = [Constraint::Length(17), Constraint::Min(10)];
        let table = Table::new(rows, widths)
            .header(
                Row::new(vec![Cell::from("time"), Cell::from("command")])
                    .style(Style::default().add_modifier(Modifier::BOLD)),
            )
            .block(Block::bordered().title(format!(
                " recent ({} shown of {}) ",
                visible.len(),
                items.len()
            )));
        f.render_widget(table, area);
    }

    fn render_add_modal(&self, f: &mut Frame) {
        let area = centered_rect(60, 30, f.area());
        let lines = vec![
            Line::from("Add a tool to track (binary name):"),
            Line::from(format!("> {}", self.input)),
            Line::from(""),
            Line::from("Enter: add (path resolved via `which`)  ·  Esc: cancel"),
        ];
        f.render_widget(ratatui::widgets::Clear, area);
        f.render_widget(
            Paragraph::new(lines)
                .block(Block::bordered().title(" add tool "))
                .wrap(Wrap { trim: false }),
            area,
        );
    }

    fn render_help(&self, f: &mut Frame) {
        let area = centered_rect(70, 70, f.area());
        let lines = vec![
            Line::from("zusage keybindings"),
            Line::from(""),
            Line::from("  List view:"),
            Line::from("    j/k or ↑/↓   move selection"),
            Line::from("    Enter         open tool detail"),
            Line::from("    s             cycle sort (uses/name/last/source)"),
            Line::from("    f             cycle source filter (cargo/brew/go/manual)"),
            Line::from("    m             cycle host filter (all/machines)"),
            Line::from("    r             rescan tools + capture new history"),
            Line::from("    n             add a manual tool"),
            Line::from("    d             remove selected tool"),
            Line::from("  Detail view:"),
            Line::from("    Tab or 1-4    switch tab (timeline/hourly/weekday/recent)"),
            Line::from("    [ ]           adjust timeline window"),
            Line::from("    j/k           scroll recent commands"),
            Line::from("    Esc           back to list"),
            Line::from("  Global:"),
            Line::from("    h or ?        this help"),
            Line::from("    q             quit"),
        ];
        f.render_widget(ratatui::widgets::Clear, area);
        f.render_widget(
            Paragraph::new(lines).block(Block::bordered().title(" help ")),
            area,
        );
    }
}

/// Is the hook present in any rc file?
pub fn hook_active(paths: &Paths) -> bool {
    crate::hook::has_hook("zsh", &paths.home)
        || crate::hook::has_hook("bash", &paths.home)
        || crate::hook::has_hook("fish", &paths.home)
}

/// Center a rect of given percentage width/height.
pub fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let popup = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup[1])[1]
}

fn peak_day(merged: Option<&crate::store::ToolStats>) -> String {
    match merged {
        Some(m) => m
            .days
            .iter()
            .max_by_key(|(_, &v)| v)
            .map(|(d, &v)| format!("{d} ({v})"))
            .unwrap_or_else(|| "-".into()),
        None => "-".into(),
    }
}

fn fmt_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn fmt_ts(ts: i64) -> String {
    chrono::Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ts.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }
    fn key_code(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn setup() -> (tempfile::TempDir, Paths) {
        let t = tempfile::TempDir::new().unwrap();
        let paths = Paths::sandbox(t.path().join("data"), t.path().join("home"));
        paths.ensure_dirs().unwrap();
        let mut reg = ToolsFile::new();
        for (i, n) in ["rg", "git", "ls"].iter().enumerate() {
            reg.tools.push(Tool {
                name: n.to_string(),
                source: Some(Source::Manual),
                path: Some(format!("/bin/{n}")),
                added_at: None,
                alias_of: None,
            });
            let _ = i;
        }
        reg.save(&paths.tools_file()).unwrap();
        // seed history with events
        std::fs::write(
            paths.home.join(".zsh_history"),
            ": 10:1;git status\n: 11:1;rg foo\n: 12:1;ls -la\n",
        )
        .unwrap();
        // Seed host identity through state.json (no global env mutation, so
        // unit tests stay safe under parallel execution).
        let mut local = crate::store::LocalState::new();
        local.host_id = "h-test".into();
        local.hostname = "testhost".into();
        local.save(&paths.state_file()).unwrap();
        (t, paths)
    }

    fn app() -> App {
        let (_t, paths) = setup();
        App::new(paths, false).unwrap()
    }

    fn render(app: &mut App, w: u16, h: u16) -> String {
        let backend = TestBackend::new(w, h);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<String>()
    }

    #[test]
    fn app_new_loads_rows_and_sorts_by_uses() {
        let a = app();
        assert_eq!(a.rows.len(), 3);
        // sorted by uses desc: git=1, rg=1, ls=1 -> tie broken by name: git, ls, rg
        assert_eq!(a.rows[0].tool.name, "git");
        assert_eq!(a.rows[0].total, 1);
        assert!(a.stats.tool_total(&[], "git") == 1);
        assert_eq!(a.report.host_id, "h-test");
    }

    #[test]
    fn sort_cycles_and_reorders() {
        let mut a = app();
        assert_eq!(a.sort, SortBy::Uses);
        a.handle_key(key('s'));
        assert_eq!(a.sort, SortBy::Name);
        a.rebuild_rows();
        assert_eq!(a.rows[0].tool.name, "git");
        a.handle_key(key('s'));
        assert_eq!(a.sort, SortBy::Last);
        a.handle_key(key('s'));
        assert_eq!(a.sort, SortBy::Source);
        a.handle_key(key('s'));
        assert_eq!(a.sort, SortBy::Uses);
    }

    #[test]
    fn navigation_wraps() {
        let mut a = app();
        assert_eq!(a.selected, 0);
        a.handle_key(key('j'));
        assert_eq!(a.selected, 1);
        a.handle_key(key('j'));
        assert_eq!(a.selected, 2);
        a.handle_key(key('j'));
        assert_eq!(a.selected, 0); // wraps
        a.handle_key(key('k'));
        assert_eq!(a.selected, 2); // wraps back
        a.handle_key(key_code(KeyCode::Down));
        assert_eq!(a.selected, 0);
        a.handle_key(key_code(KeyCode::Up));
        assert_eq!(a.selected, 2);
    }

    #[test]
    fn enter_opens_detail_esc_returns() {
        let mut a = app();
        assert_eq!(a.view, View::List);
        a.handle_key(key_code(KeyCode::Enter));
        assert_eq!(a.view, View::Detail);
        assert_eq!(a.detail_tab, 0);
        a.handle_key(key_code(KeyCode::Esc));
        assert_eq!(a.view, View::List);
    }

    #[test]
    fn detail_tabs_and_window() {
        let mut a = app();
        a.handle_key(key_code(KeyCode::Enter));
        a.handle_key(key_code(KeyCode::Tab));
        assert_eq!(a.detail_tab, 1);
        a.handle_key(key('3'));
        assert_eq!(a.detail_tab, 2);
        a.handle_key(key('4'));
        assert_eq!(a.detail_tab, 3);
        a.handle_key(key('h'));
        assert_eq!(a.detail_tab, 2);
        a.handle_key(key('l'));
        assert_eq!(a.detail_tab, 3);
        // window cycles
        assert_eq!(a.window_days, 30);
        a.handle_key(key('['));
        assert_eq!(a.window_days, 14);
        a.handle_key(key('['));
        assert_eq!(a.window_days, 7);
        a.handle_key(key('[')); // clamps at 7
        assert_eq!(a.window_days, 7);
        a.handle_key(key(']'));
        assert_eq!(a.window_days, 14);
        a.handle_key(key(']'));
        a.handle_key(key(']'));
        a.handle_key(key(']'));
        a.handle_key(key(']'));
        assert_eq!(a.window_days, 365); // clamps at 365
    }

    #[test]
    fn adding_modal_flow() {
        let mut a = app();
        a.handle_key(key('n'));
        assert_eq!(a.mode, Mode::Adding);
        a.handle_key(key('t'));
        a.handle_key(key('o'));
        a.handle_key(key('o'));
        a.handle_key(key('l'));
        assert_eq!(a.input, "tool");
        a.handle_key(key_code(KeyCode::Esc));
        assert_eq!(a.mode, Mode::Normal);
        assert_eq!(a.input, "");
        // add flow
        a.handle_key(key('n'));
        for c in "mytool".chars() {
            a.handle_key(key(c));
        }
        a.handle_key(key_code(KeyCode::Enter));
        assert_eq!(a.mode, Mode::Normal);
        // registry saved + rows refreshed
        let reg = ToolsFile::load(&a.paths.tools_file()).unwrap();
        assert!(reg.tools.iter().any(|t| t.name == "mytool"));
        assert!(a.rows.iter().any(|r| r.tool.name == "mytool"));
    }

    #[test]
    fn remove_tool_updates_registry() {
        let mut a = app();
        // select "ls" (index 1 after sort by uses: git, ls, rg)
        a.handle_key(key('j'));
        a.handle_key(key('d'));
        let reg = ToolsFile::load(&a.paths.tools_file()).unwrap();
        assert!(!reg.tools.iter().any(|t| t.name == "ls"));
        assert!(!a.rows.iter().any(|r| r.tool.name == "ls"));
    }

    #[test]
    fn source_filter_cycles() {
        let mut a = app();
        // all tools are Manual -> filter by cargo shows nothing
        a.handle_key(key('f'));
        assert_eq!(a.source_filter, Some(Source::Cargo));
        assert!(a.rows.is_empty());
        a.handle_key(key('f'));
        a.handle_key(key('f'));
        a.handle_key(key('f'));
        assert_eq!(a.source_filter, Some(Source::Manual));
        assert_eq!(a.rows.len(), 3);
        a.handle_key(key('f'));
        assert_eq!(a.source_filter, None);
        assert_eq!(a.rows.len(), 3);
    }

    #[test]
    fn host_filter_cycles() {
        let mut a = app();
        assert_eq!(a.host_filter, None);
        assert_eq!(a.hosts.len(), 1); // h-test
        a.handle_key(key('m'));
        assert_eq!(a.host_filter.as_deref(), Some("h-test"));
        a.handle_key(key('m'));
        assert_eq!(a.host_filter, None); // wraps
    }

    #[test]
    fn quit_via_q() {
        let mut a = app();
        // the first `q` quits immediately
        assert!(a.handle_key(key('q')));
        assert!(a.quit);
        // q inside the help modal only closes help
        let mut a2 = app();
        a2.mode = Mode::Help;
        assert!(!a2.handle_key(key('q')));
        assert_eq!(a2.mode, Mode::Normal);
        // q while typing appends the character
        let mut a3 = app();
        a3.mode = Mode::Adding;
        assert!(!a3.handle_key(key('q')));
        assert_eq!(a3.input, "q");
    }

    #[test]
    fn help_modal_toggles() {
        let mut a = app();
        a.handle_key(key('h'));
        assert_eq!(a.mode, Mode::Help);
        a.handle_key(key_code(KeyCode::Esc));
        assert_eq!(a.mode, Mode::Normal);
        a.handle_key(key('?'));
        assert_eq!(a.mode, Mode::Help);
        a.handle_key(key('h'));
        assert_eq!(a.mode, Mode::Normal);
    }

    #[test]
    fn rescan_refreshes() {
        let mut a = app();
        assert_eq!(a.report.events_ingested, 3);
        a.handle_key(key('r'));
        assert_eq!(a.report.events_ingested, 0); // nothing new
        assert!(a.message.is_some());
    }

    #[test]
    fn render_list_shows_rows_at_multiple_sizes() {
        let mut a = app();
        for (w, h) in [(40, 12), (80, 24), (120, 40)] {
            let out = render(&mut a, w, h);
            assert!(out.contains("git"), "size {w}x{h}: {out}");
            assert!(out.contains("rg"));
            assert!(out.contains("ls"));
            assert!(out.contains("Uses"));
            assert!(out.contains("zusage"));
        }
    }

    #[test]
    fn health_line_variants() {
        let mut a = app();
        // error-level findings
        a.health = vec![Finding {
            level: Level::Err,
            shell: "zsh",
            title: "t".into(),
            detail: "d".into(),
            fix: Some("fix".into()),
        }];
        assert!(a.health_line().contains("issue(s) need attention"));
        // warn-level findings
        a.health = vec![Finding {
            level: Level::Warn,
            shell: "zsh",
            title: "t".into(),
            detail: "d".into(),
            fix: None,
        }];
        assert!(a.health_line().contains("suggestion"));
        // clean
        a.health = vec![Finding {
            level: Level::Ok,
            shell: "zsh",
            title: "t".into(),
            detail: "d".into(),
            fix: None,
        }];
        assert!(a.health_line().contains("healthy"));
    }

    #[test]
    fn recent_tab_fallback_to_raw_cmds() {
        let mut a = app();
        // recent map is empty for this session; inject raw commands into stats
        if let Some(h) = a.stats.hosts.get_mut("h-test") {
            if let Some(t) = h.tools.get_mut("ls") {
                t.raw_cmds.insert("ls -la".into(), 5);
            }
        }
        a.recent.clear();
        a.view = View::Detail;
        a.detail_tab = 3;
        a.selected = 2; // ls (sorted by uses: git, ls, rg -> index 1 actually)
        a.selected = a.rows.iter().position(|r| r.tool.name == "ls").unwrap();
        let out = render(&mut a, 80, 24);
        assert!(out.contains("ls -la"), "out: {out}");
    }

    #[test]
    fn recent_tab_empty_state() {
        let mut a = app();
        a.recent.clear();
        a.view = View::Detail;
        a.detail_tab = 3;
        let out = render(&mut a, 80, 24);
        assert!(out.contains("No recent commands"), "out: {out}");
    }

    #[test]
    fn add_tool_failure_sets_message() {
        let mut a = app();
        a.add_tool(""); // empty name -> error message, no registry change
        assert!(a.message.as_deref().unwrap_or("").contains("add failed"));
    }

    #[test]
    fn cycle_host_filter_with_no_hosts() {
        let t = tempfile::TempDir::new().unwrap();
        let paths = Paths::sandbox(t.path().join("data"), t.path().join("home"));
        paths.ensure_dirs().unwrap();
        let mut a = App::new(paths, false).unwrap();
        assert!(a.hosts.is_empty());
        a.cycle_host_filter();
        assert_eq!(a.host_filter, None);
        // host filter cycles through hosts then back to all
        a.hosts = vec!["h1".to_string(), "h2".to_string()];
        a.cycle_host_filter();
        assert_eq!(a.host_filter.as_deref(), Some("h1"));
        a.cycle_host_filter();
        assert_eq!(a.host_filter.as_deref(), Some("h2"));
        a.cycle_host_filter();
        assert_eq!(a.host_filter, None);
    }

    #[test]
    fn detail_distribution_tables_render_rows() {
        let mut a = app();
        // Seed today's data so the 30-day window is not empty.
        let today = chrono::Local::now()
            .date_naive()
            .format("%Y-%m-%d")
            .to_string();
        for t in ["git", "ls"] {
            if let Some(h) = a.stats.hosts.get_mut("h-test") {
                if let Some(s) = h.tools.get_mut(t) {
                    s.days.insert(today.clone(), 3);
                    s.hours[8] = 3;
                    s.weekdays[3] = 3;
                }
            }
        }
        a.rebuild_rows();
        a.handle_key(key_code(KeyCode::Enter));
        // timeline tab: date labels + counts + bar column (7-day window so
        // today's row with the seeded count is visible)
        a.detail_tab = 0;
        a.handle_key(key('[')); // 30 -> 14
        a.handle_key(key('[')); // 14 -> 7
        let out = render(&mut a, 80, 24);
        assert!(out.contains("daily usage"), "out: {out}");
        assert!(out.contains("trend"), "out: {out}");
        assert!(out.contains(" 3 "), "out: {out}");
        // hourly tab: 08:00 bucket has the events
        a.detail_tab = 1;
        let out2 = render(&mut a, 80, 24);
        assert!(out2.contains("08:00"), "out2: {out2}");
        assert!(out2.contains("uses"), "out2: {out2}");
        // weekday tab: all seven rows render
        a.detail_tab = 2;
        let out3 = render(&mut a, 80, 24);
        for day in ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"] {
            assert!(out3.contains(day), "missing {day} in: {out3}");
        }
    }

    #[test]
    fn detail_distribution_empty_state() {
        let t = tempfile::TempDir::new().unwrap();
        let paths = Paths::sandbox(t.path().join("data"), t.path().join("home"));
        paths.ensure_dirs().unwrap();
        let mut reg = ToolsFile::new();
        reg.tools.push(Tool {
            name: "git".into(),
            source: Some(Source::Manual),
            path: None,
            added_at: None,
            alias_of: None,
        });
        reg.save(&paths.tools_file()).unwrap();
        let mut a = App::new(paths, false).unwrap();
        a.handle_key(key_code(KeyCode::Enter));
        a.detail_tab = 1;
        let out = render(&mut a, 80, 24);
        assert!(out.contains("no timestamped data yet"), "out: {out}");
    }

    #[test]
    fn render_large_window_and_scroll() {
        let mut a = app();
        a.handle_key(key_code(KeyCode::Enter));
        a.window_days = 365;
        let out = render(&mut a, 60, 20);
        assert!(out.contains("daily usage"));
        // scroll in recent tab
        a.detail_tab = 3;
        a.handle_key(key('j'));
        a.handle_key(key('j'));
        assert_eq!(a.scroll, 2);
        a.handle_key(key('k'));
        assert_eq!(a.scroll, 1);
        let _ = render(&mut a, 60, 20);
    }

    #[test]
    fn compute_health_reads_bash_rc() {
        let (t, paths) = setup();
        let home = t.path().join("home");
        std::fs::write(home.join(".bashrc"), "export HISTSIZE=100\n").unwrap();
        let a = App::new(paths, false).unwrap();
        assert!(!a.health.is_empty());
    }

    #[test]
    fn ts_coverage_math() {
        let a = app();
        // empty stats -> 0.0
        let mut b = App::new(a.paths.clone(), false).unwrap();
        b.stats = StatsDb::new();
        assert_eq!(b.ts_coverage(), 0.0);
        assert_eq!(a.ts_coverage(), 1.0); // all ts events
    }

    #[test]
    fn render_detail_all_tabs() {
        let mut a = app();
        a.handle_key(key_code(KeyCode::Enter));
        for tab in 0..4 {
            a.detail_tab = tab;
            for (w, h) in [(40, 12), (80, 24)] {
                let out = render(&mut a, w, h);
                assert!(out.contains("timeline") || tab > 0);
                assert!(!out.contains("PANIC"));
            }
        }
    }

    #[test]
    fn render_empty_states() {
        let t = tempfile::TempDir::new().unwrap();
        let paths = Paths::sandbox(t.path().join("data"), t.path().join("home"));
        paths.ensure_dirs().unwrap();
        let mut a = App::new(paths, false).unwrap();
        let out = render(&mut a, 60, 20);
        assert!(!out.is_empty());
        assert!(a.rows.is_empty());
        // detail view on empty selection is a no-op
        a.view = View::Detail;
        let out2 = render(&mut a, 60, 20);
        assert!(!out2.is_empty());
    }

    #[test]
    fn render_modals() {
        let mut a = app();
        a.handle_key(key('n'));
        a.input = "mytool".into();
        let out = render(&mut a, 60, 20);
        assert!(out.contains("add tool"));
        assert!(out.contains("mytool"));
        a.mode = Mode::Normal;
        a.handle_key(key('h'));
        let out2 = render(&mut a, 60, 20);
        assert!(out2.contains("help"));
        assert!(out2.contains("keybindings"));
    }

    #[test]
    fn centered_rect_math() {
        let area = Rect::new(0, 0, 100, 50);
        let r = centered_rect(50, 50, area);
        assert_eq!(r.width, 50);
        assert_eq!(r.height, 25);
        assert_eq!(r.x, 25);
        // ratatui rounds leftover rows; accept either split
        assert!(r.y == 12 || r.y == 13, "y={}", r.y);
    }

    #[test]
    fn fmt_helpers() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(1000), "1,000");
        assert_eq!(fmt_count(1234567), "1,234,567");
        assert!(fmt_ts(0).contains("1970"));
        assert!(!fmt_ts(i64::MAX).is_empty());
    }

    #[test]
    fn spark_and_peak_helpers() {
        let m = crate::store::ToolStats::new();
        assert_eq!(peak_day(Some(&m)), "-");
        let mut m2 = crate::store::ToolStats::new();
        m2.days.insert("2025-07-01".into(), 3);
        m2.days.insert("2025-07-02".into(), 9);
        assert_eq!(peak_day(Some(&m2)), "2025-07-02 (9)");
    }

    #[test]
    fn health_line_reflects_findings() {
        let a = app();
        assert!(!a.health.is_empty());
        let line = a.health_line();
        assert!(line.contains("doctor") || line.contains("healthy"));
    }

    #[test]
    fn host_breakdown_string() {
        let a = app();
        let s = a.host_breakdown("git");
        assert!(s.contains("testhost"), "breakdown: {s}");
        assert!(a.host_breakdown("nope") == "-");
    }

    #[test]
    fn move_selection_noop_on_empty() {
        let t = tempfile::TempDir::new().unwrap();
        let paths = Paths::sandbox(t.path().join("data"), t.path().join("home"));
        paths.ensure_dirs().unwrap();
        let mut a = App::new(paths, false).unwrap();
        a.move_selection(1);
        assert_eq!(a.selected, 0);
    }
}
