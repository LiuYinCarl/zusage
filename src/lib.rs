//! zusage: track usage frequency and time distribution of CLI tools.
//!
//! Library crate: every module is public so unit, integration and performance
//! tests can exercise the real parsing / capture / aggregation pipeline.

pub mod agent;
pub mod capture;
pub mod chart;
pub mod cli;
pub mod doctor;
pub mod history;
pub mod hook;
pub mod stats;
pub mod store;
pub mod tool;
pub mod ui;
pub mod util;

use std::io;
use std::path::Path;

use anyhow::Result;
use clap::Parser;
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};

use crate::cli::{AgentAction, Cli, Command, HookAction};
use crate::store::{LocalState, Paths, Source, StatsDb, ToolsFile};

/// Entry point: parse args and dispatch.
pub fn run() -> Result<()> {
    let cli = Cli::parse();
    let paths = Paths::detect();

    match cli.command {
        None => run_tui(&paths),
        Some(Command::Capture { file, host, force }) => {
            if let Some(f) = file {
                let kind = detect_history_kind(&f);
                let host = host.unwrap_or_else(|| "import".to_string());
                let rep = capture::capture_foreign_file(&f, &kind, &host, &paths)?;
                println!(
                    "imported {} events from {} ({} matched, {} skipped)",
                    rep.events,
                    f.display(),
                    rep.matched,
                    rep.skipped
                );
            } else {
                let rep = capture::capture_local(&paths, force)?;
                println!(
                    "captured: {} files read, {} events ingested ({} matched, {} skipped), {} tools tracked",
                    rep.files_read, rep.events_ingested, rep.matched, rep.skipped, rep.tools_known
                );
            }
            Ok(())
        }
        Some(Command::Scan) => cmd_scan(&paths),
        Some(Command::List { sort, host, source }) => {
            cmd_list(&paths, &sort, host.as_deref(), source.as_deref())
        }
        Some(Command::Stats { name, days, host }) => {
            cmd_stats(&paths, &name, days, host.as_deref())
        }
        Some(Command::Add {
            name,
            path,
            alias_of,
        }) => cmd_add(&paths, &name, path.as_deref(), alias_of.as_deref()),
        Some(Command::Remove { name }) => cmd_remove(&paths, &name),
        Some(Command::Import { file }) => cmd_import(&paths, &file),
        Some(Command::Hook { action }) => cmd_hook(&paths, action),
        Some(Command::Agent { action }) => cmd_agent(action),
        Some(Command::Doctor { apply }) => cmd_doctor(&paths, apply),
    }
}

// ---------------------------------------------------------------------------
// TUI
// ---------------------------------------------------------------------------

fn run_tui(paths: &Paths) -> Result<()> {
    // Panic hook: restore the terminal before unwinding so the user is not
    // stranded in raw mode.
    let orig_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        orig_hook(info);
    }));

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    let mut terminal = ratatui::Terminal::new(backend)?;

    let mut app = match ui::App::new(paths.clone(), false) {
        Ok(a) => a,
        Err(e) => {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), LeaveAlternateScreen);
            anyhow::bail!("failed to initialize: {e:#}");
        }
    };

    let res = event_loop(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    res
}

fn event_loop<B: ratatui::backend::Backend>(
    terminal: &mut ratatui::Terminal<B>,
    app: &mut ui::App,
) -> Result<()> {
    loop {
        terminal.draw(|f| app.render(f))?;
        if event::poll(std::time::Duration::from_millis(200))? {
            match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    if app.handle_key(k) {
                        return Ok(());
                    }
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Subcommand implementations
// ---------------------------------------------------------------------------

fn cmd_scan(paths: &Paths) -> Result<()> {
    // Discovery now happens inside capture_local (TUI, agent and scan all
    // share it), so `scan` is a capture run plus a summary.
    let rep = capture::capture_local(paths, false)?;
    let registry = ToolsFile::load(&paths.tools_file())?;
    println!("tools: {}", registry.tools.len());
    for (source, n) in crate::tool::count_by_source(&registry) {
        println!("  {}: {}", source.label(), n);
    }
    println!(
        "capture: {} files, {} events ({} matched, {} skipped) host={} ({})",
        rep.files_read, rep.events_ingested, rep.matched, rep.skipped, rep.host_id, rep.hostname
    );
    let event_count = crate::store::read_events(&paths.events_file())?.len();
    println!("events.log: {event_count} events retained");
    Ok(())
}

fn cmd_list(paths: &Paths, sort: &str, host: Option<&str>, source: Option<&str>) -> Result<()> {
    let registry = ToolsFile::load(&paths.tools_file())?;
    if registry.tools.is_empty() {
        eprintln!(
            "no tools tracked yet — run `zusage scan` (or just `zusage`) to discover cargo/brew/go binaries"
        );
        return Ok(());
    }
    let stats = StatsDb::load(&paths.stats_file())?;
    let host_ids = resolve_hosts(&stats, host);
    let source_filter = match source {
        Some(s) => match Source::ALL.iter().find(|c| c.label() == s) {
            Some(c) => Some(*c),
            None => anyhow::bail!(
                "unknown source filter: {s} ({})",
                Source::ALL
                    .iter()
                    .map(|c| c.label())
                    .collect::<Vec<_>>()
                    .join("|")
            ),
        },
        None => None,
    };

    let mut rows: Vec<(String, String, String, u64, String)> = registry
        .tools
        .iter()
        .filter(|t| t.alias_of.is_none())
        .filter(|t| match source_filter {
            None => true,
            Some(s) => t.source == Some(s),
        })
        .map(|t| {
            let total = stats.tool_total(&host_ids, &t.name);
            let last = stats::merged_tool(&stats, &host_ids, &t.name)
                .and_then(|m| m.last_used)
                .unwrap_or_else(|| "-".into());
            (
                t.name.clone(),
                t.source
                    .map(|s| s.label().to_string())
                    .unwrap_or_else(|| "-".into()),
                t.path.clone().unwrap_or_else(|| "-".into()),
                total,
                last,
            )
        })
        .collect();
    match sort {
        "name" => rows.sort_by(|a, b| a.0.cmp(&b.0)),
        "last" => rows.sort_by(|a, b| b.4.cmp(&a.4)),
        "source" => rows.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0))),
        _ => rows.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0))), // uses
    }

    println!(
        "{:<20} {:<8} {:<30} {:>10}  LAST USED",
        "NAME", "SOURCE", "PATH", "USES"
    );
    for (name, source, path, uses, last) in &rows {
        println!("{name:<20} {source:<8} {path:<30} {uses:>10}  {last}");
    }
    println!(
        "total: {} tools, {} uses",
        rows.len(),
        rows.iter().map(|r| r.3).sum::<u64>()
    );
    Ok(())
}

fn cmd_stats(paths: &Paths, name: &str, days: u32, host: Option<&str>) -> Result<()> {
    let registry = ToolsFile::load(&paths.tools_file())?;
    let resolved = crate::tool::resolve_name(&registry, name);
    let stats = StatsDb::load(&paths.stats_file())?;
    let host_ids = resolve_hosts(&stats, host);
    let Some(merged) = stats::merged_tool(&stats, &host_ids, &resolved) else {
        anyhow::bail!(
            "no stats for tool '{name}' (is it tracked? run `zusage add {name}` or `zusage scan`)"
        );
    };
    let total = stats.tool_total(&host_ids, &resolved);
    let peak = merged
        .days
        .iter()
        .max_by_key(|(_, &v)| v)
        .map(|(d, &v)| format!("{d} ({v})"))
        .unwrap_or_else(|| "-".into());

    println!("{name} — {} uses", total);
    println!(
        "  avg/day ({}d): {:.1} | peak: {peak} | first: {} | last: {}",
        days,
        if days == 0 {
            0.0
        } else {
            total as f64 / days as f64
        },
        merged.first_seen.clone().unwrap_or_else(|| "-".into()),
        merged.last_used.clone().unwrap_or_else(|| "-".into()),
    );
    if !host_ids.is_empty() {
        for h in &host_ids {
            println!(
                "  host {}: {}",
                stats.host_label(h),
                stats.tool_total(std::slice::from_ref(h), &resolved)
            );
        }
    }

    // Timeline
    println!("\nlast {days} days:");
    let series = stats::daily_series(&stats, &host_ids, &resolved);
    let today = chrono::Local::now().date_naive();
    let filled = crate::chart::fill_daily_series(&series, days, today);
    let bars: Vec<(String, u32)> = filled
        .into_iter()
        .filter(|(_, v)| *v > 0)
        .map(|(d, v)| (crate::chart::short_date(&d), v))
        .collect();
    print!("{}", crate::chart::render_bars(&bars, 40));

    // Hour distribution
    println!("\nhour-of-day (all data):");
    let hours = stats::hour_series(&stats, &host_ids, &resolved);
    let hour_bars: Vec<(String, u32)> = hours
        .iter()
        .enumerate()
        .map(|(i, &v)| (format!("{:02}h", i), v))
        .collect();
    print!("{}", crate::chart::render_bars(&hour_bars, 40));

    // Weekday distribution
    println!("\nday-of-week:");
    let weekdays = stats::weekday_series(&stats, &host_ids, &resolved);
    let wd_names = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    let wd_bars: Vec<(String, u32)> = weekdays
        .iter()
        .enumerate()
        .map(|(i, &v)| (wd_names[i].to_string(), v))
        .collect();
    print!("{}", crate::chart::render_bars(&wd_bars, 40));

    // Top raw commands
    if !merged.raw_cmds.is_empty() {
        println!("\ntop commands (no timestamp):");
        for (cmd, n) in stats::top_raw_cmds(&merged, 10) {
            println!("  {n:>4}  {cmd}");
        }
    }
    Ok(())
}

fn cmd_add(paths: &Paths, name: &str, path: Option<&Path>, alias_of: Option<&str>) -> Result<()> {
    let mut registry = ToolsFile::load(&paths.tools_file())?;
    if let Some(existing) = crate::tool::find_tool(&registry, name) {
        println!(
            "note: '{}' is already tracked ({})",
            name,
            existing.source.map(|s| s.label()).unwrap_or("unknown")
        );
    }
    let path_str = match path {
        Some(p) => Some(p.to_string_lossy().to_string()),
        None => crate::tool::which(name).map(|p| p.to_string_lossy().to_string()),
    };
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    crate::tool::add_manual(
        &mut registry,
        name,
        path_str,
        alias_of.map(|s| s.to_string()),
        &today,
    )?;
    registry.save(&paths.tools_file())?;
    println!("added {name}");
    Ok(())
}

fn cmd_remove(paths: &Paths, name: &str) -> Result<()> {
    let mut registry = ToolsFile::load(&paths.tools_file())?;
    if crate::tool::remove_tool(&mut registry, name) {
        registry.save(&paths.tools_file())?;
        println!("removed {name}");
    } else {
        anyhow::bail!("tool '{name}' not found in registry");
    }
    Ok(())
}

fn cmd_import(paths: &Paths, file: &Path) -> Result<()> {
    let (total, matched) = capture::import_file(file, paths)?;
    println!(
        "imported {file:?}: {total} events, {matched} matched (idempotent; re-imports add nothing)"
    );
    Ok(())
}

fn cmd_hook(paths: &Paths, action: HookAction) -> Result<()> {
    match action {
        HookAction::Install { shell } => {
            let shell = shell.unwrap_or_else(detect_shell);
            let log = paths.usage_log();
            let rc = hook::install_hook(&shell, &paths.home, &log)?;
            // Record hook install time so history backfill stops there, and
            // initialize host identity (same as capture does).
            let mut local = LocalState::load(&paths.state_file())?;
            if local.host_id.is_empty() {
                local.host_id = capture::detect_host_id();
            }
            if local.hostname.is_empty() {
                local.hostname = capture::hostname();
            }
            if local.hook_installed_ts.is_none() {
                local.hook_installed_ts = Some(history::unix_now());
            }
            local.save(&paths.state_file())?;
            println!("installed {shell} hook in {}", rc.display());
            println!("commands will be logged to {}", log.display());
        }
        HookAction::Uninstall { shell } => {
            let shell = shell.unwrap_or_else(detect_shell);
            let (rc, removed) = hook::uninstall_hook(&shell, &paths.home)?;
            if removed {
                println!("removed {shell} hook from {}", rc.display());
            } else {
                println!("no {shell} hook found in {}", rc.display());
            }
        }
    }
    Ok(())
}

fn detect_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .and_then(|s| {
            s.rsplit('/').next().map(|b| {
                if b.contains("zsh") {
                    "zsh".to_string()
                } else if b.contains("bash") {
                    "bash".to_string()
                } else if b.contains("fish") {
                    "fish".to_string()
                } else {
                    b.to_string()
                }
            })
        })
        .unwrap_or_else(|| "zsh".to_string())
}

fn cmd_agent(action: AgentAction) -> Result<()> {
    match action {
        AgentAction::Install { interval } => {
            let bin = std::env::current_exe()?;
            let written = agent::install_agent(&bin, interval)?;
            for p in &written {
                println!("wrote {}", p.display());
            }
            println!("agent installed (interval {interval}s)");
        }
        AgentAction::Uninstall => {
            let removed = agent::uninstall_agent()?;
            for p in &removed {
                println!("removed {}", p.display());
            }
            println!("agent uninstalled");
        }
        AgentAction::Status => {
            println!("agent: {}", agent::agent_status());
        }
    }
    Ok(())
}

fn cmd_doctor(paths: &Paths, apply: bool) -> Result<()> {
    let mut findings = Vec::new();
    for (shell, cfg) in doctor::read_rc_files(&paths.home) {
        match shell {
            "zsh" => {
                let has_ts = doctor::history_has_timestamps(
                    "zsh",
                    &std::fs::read_to_string(paths.home.join(".zsh_history")).unwrap_or_default(),
                );
                findings.extend(doctor::check_zsh(&cfg, has_ts));
            }
            "bash" => {
                let has_ts = doctor::history_has_timestamps(
                    "bash",
                    &std::fs::read_to_string(paths.home.join(".bash_history")).unwrap_or_default(),
                );
                findings.extend(doctor::check_bash(&cfg, has_ts));
            }
            _ => {}
        }
    }
    // fish check (timestamps by default; just presence + hook).
    let fish_history = paths.home.join(".local/share/fish/fish_history");
    findings.extend(doctor::check_fish(
        fish_history.exists(),
        ui::hook_active(paths),
    ));
    let has_hook = hook_active(paths);
    let has_agent = agent::agent_installed();
    let ts_coverage = ts_coverage_from_disk(paths);
    let now = history::unix_now();
    let last_capture = LocalState::load(&paths.state_file())?.last_capture_ts;
    findings.extend(doctor::check_data_sources(
        has_hook,
        has_agent,
        ts_coverage,
        last_capture,
        now,
    ));
    findings.push(doctor::Finding {
        level: doctor::Level::Ok,
        shell: "data",
        title: "storage".into(),
        detail: format!(
            "{} (tools.json, stats.json, events.log)",
            paths.data_dir.display()
        ),
        fix: None,
    });

    print!("{}", doctor::format_report(&findings));
    if doctor::needs_attention(&findings) {
        println!(
            "\n{} issue(s) need attention; `--apply` can append fixes to your rc files.",
            findings
                .iter()
                .filter(|f| f.level == doctor::Level::Err)
                .count()
        );
    } else {
        println!("\nall clear.");
    }

    if apply {
        // Group writable fixes per shell and write one `#####`-delimited block
        // per rc file (instead of scattered lines). `zusage ...` suggestions are
        // commands for the user to run, not shell config — never written.
        let mut per_shell: std::collections::BTreeMap<&str, Vec<String>> = Default::default();
        for f in &findings {
            if let Some(fix) = &f.fix {
                // `zusage ...` lines are commands for the user to run (e.g.
                // `zusage hook install`), not shell config — never write them
                // into rc files. Comment-only mentions are harmless and kept.
                let keep: Vec<&str> = fix
                    .lines()
                    .filter(|l| !l.trim_start().starts_with("zusage "))
                    .collect();
                if keep.is_empty() {
                    continue;
                }
                per_shell.entry(f.shell).or_default().push(keep.join("\n"));
            }
        }
        let mut applied = 0;
        for (shell, fixes) in per_shell {
            let rc = match shell {
                "zsh" => paths.home.join(".zshrc"),
                "bash" => paths.home.join(".bashrc"),
                _ => continue,
            };
            doctor::apply_block(&rc, &fixes.join("\n"))?;
            applied += fixes.len();
        }
        println!("applied {applied} fixes (review your rc files)");
    }
    Ok(())
}

fn ts_coverage_from_disk(paths: &Paths) -> f64 {
    match StatsDb::load(&paths.stats_file()) {
        Ok(db) => {
            let total: u64 = db
                .hosts
                .values()
                .map(|h| h.tools.values().map(|t| t.total()).sum::<u64>())
                .sum();
            if total == 0 {
                return 0.0;
            }
            let raw: u64 = db
                .hosts
                .values()
                .map(|h| h.tools.values().map(|t| t.raw_count as u64).sum::<u64>())
                .sum();
            1.0 - raw as f64 / total as f64
        }
        Err(_) => 0.0,
    }
}

/// Resolve `--host` (id or hostname) to host ids; empty query = all hosts.
fn resolve_hosts(stats: &StatsDb, host: Option<&str>) -> Vec<String> {
    match host {
        None => Vec::new(),
        Some(q) => {
            let matches: Vec<String> = stats
                .hosts
                .iter()
                .filter(|(id, h)| id.as_str() == q || h.hostname == q)
                .map(|(id, _)| id.clone())
                .collect();
            if matches.is_empty() {
                vec![q.to_string()]
            } else {
                matches
            }
        }
    }
}

fn hook_active(paths: &Paths) -> bool {
    ui::hook_active(paths)
}

/// Detect the history format of a foreign file from its name/content.
fn detect_history_kind(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if name.contains("fish") {
        "fish".to_string()
    } else if name.contains("bash") {
        "bash".to_string()
    } else if name.contains("zsh") || name.contains("zhistory") {
        "zsh".to_string()
    } else {
        // Sniff content: extended zsh header vs fish yaml vs bash hashtag.
        if let Ok(s) = std::fs::read_to_string(path) {
            if s.contains("- cmd:") {
                "fish".to_string()
            } else if s.lines().any(|l| {
                l.starts_with(": ")
                    && l[2..]
                        .chars()
                        .next()
                        .map(|c| c.is_ascii_digit())
                        .unwrap_or(false)
            }) {
                "zsh".to_string()
            } else {
                "bash".to_string()
            }
        } else {
            "zsh".to_string()
        }
    }
}

/// Test-only shared state. `ENV_LOCK` serializes unit tests that mutate global
/// environment variables so parallel execution cannot race (same pattern as
/// basilk's ENV_LOCK).
#[cfg(test)]
pub(crate) mod testutil {
    use std::sync::{Mutex, MutexGuard};

    pub static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Lock for the whole test; survives poisoning from a failed peer test.
    pub fn env_lock() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }
}
