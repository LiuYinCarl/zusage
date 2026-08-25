//! Capture pipeline: read local shell histories and the hook inbox using
//! offset cursors (diff-only), parse, match tools, merge into stats and append
//! to the durable event log. Also handles importing foreign history files and
//! foreign event/stats logs (multi-machine aggregation).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};

use crate::history::{self, Plan};
use crate::stats::{apply_events, merge_max, IngestReport};
use crate::store::{
    append_events, CaptureState, Event, FileCursor, LocalState, Paths, StatsDb, ToolsFile,
};
use crate::tool;

const COMPACT_THRESHOLD: usize = 100_000;
const COMPACT_KEEP: usize = 50_000;

/// Summary of a capture run.
#[derive(Debug, Default)]
pub struct CaptureReport {
    pub files_read: usize,
    pub events_ingested: usize,
    pub matched: usize,
    pub skipped: usize,
    pub new_events: usize,
    pub tools_known: usize,
    pub host_id: String,
    pub hostname: String,
    /// Recent commands per tool (bounded), for the TUI detail view.
    pub recent: BTreeMap<String, Vec<(Option<i64>, String)>>,
}

/// Ingest everything new from the local machine: history files + hook inbox.
/// `force` ignores cursors (full re-read; dedup still prevents double counts).
pub fn capture_local(paths: &Paths, force: bool) -> Result<CaptureReport> {
    paths.ensure_dirs()?;

    // --- load state + discover tools ----------------------------------------
    let mut tools = ToolsFile::load(&paths.tools_file())?;
    // Discovery is part of every capture (TUI start, `r`, the agent, `scan`),
    // so newly installed tools show up without an explicit scan.
    let discovered = tool::discover_all(paths);
    let aliases = tool::aliases_from_rc(paths);
    let before = serde_json::to_vec(&tools)?;
    tool::merge_discovered(&mut tools, &discovered)?;
    tool::sync_aliases(&mut tools, &aliases);
    tool::resolve_alias_chains(&mut tools);
    tool::sort_by_name(&mut tools);
    if serde_json::to_vec(&tools)? != before {
        tools.save(&paths.tools_file())?;
    }
    let mut stats = StatsDb::load(&paths.stats_file())?;
    let mut cursors = CaptureState::load(&paths.history_state_file())?;
    let mut local = LocalState::load(&paths.state_file())?;
    if local.host_id.is_empty() {
        local.host_id = detect_host_id();
    }
    if local.hostname.is_empty() {
        local.hostname = hostname();
    }
    let host = local.host_id.clone();
    let hostname = local.hostname.clone();
    let (names, aliases) = tool::build_indexes(&tools);

    let mut report = CaptureReport {
        host_id: host.clone(),
        hostname: hostname.clone(),
        ..Default::default()
    };
    report.tools_known = tools.tools.len();

    let mut events: Vec<Event> = Vec::new();

    // --- hook inbox (authoritative real-time source) -------------------------
    let hook_log = paths.usage_log();
    let (data, cursor) = read_by_plan(&hook_log, cursors.files.get(&hook_key(&hook_log)), force);
    cursors.files.insert(hook_key(&hook_log), cursor);
    if !data.is_empty() {
        let parsed = history::parse_hook_log(&history::lossy(&data));
        events.extend(
            parsed
                .into_iter()
                .map(|(ts, cmd)| Event::new(Some(ts), "hook", &host, cmd)),
        );
        report.files_read += 1;
    }

    // Infer hook install time from the log's first entry (legacy setups).
    if local.hook_installed_ts.is_none() {
        if let Ok(text) = std::fs::read_to_string(&hook_log) {
            if let Some((ts, _)) = history::parse_hook_log(&text).first() {
                local.hook_installed_ts = Some(*ts);
            }
        }
    }

    // --- shell histories (only backfill entries older than the hook era) -----
    let hook_start = local.hook_installed_ts;
    for (kind, path) in paths.history_files() {
        let key = format!("{kind}:{}", path.display());
        let (data, cursor) = read_by_plan(&path, cursors.files.get(&key), force);
        cursors.files.insert(key.clone(), cursor);
        if data.is_empty() {
            continue;
        }
        report.files_read += 1;
        let parsed = parse_kind(&kind, &data);
        let mut evs: Vec<Event> = parsed
            .into_iter()
            .map(|(ts, cmd)| Event::new(ts, &kind, &host, cmd))
            .collect();
        if let Some(start) = hook_start {
            evs.retain(|e| e.ts.map(|t| t < start).unwrap_or(false));
        }
        events.extend(evs);
    }

    // --- apply + persist -------------------------------------------------------
    let rep = apply_events(&mut stats, &events, &host, &hostname, &names, &aliases);
    report.events_ingested = rep.events;
    report.matched = rep.matched;
    report.skipped = rep.skipped;
    report.recent = rep.recent;

    if !events.is_empty() {
        append_events(&paths.events_file(), &events)
            .with_context(|| "append events".to_string())?;
        report.new_events = events.len();
        // Only touch stats when there is something new (keeps idle captures
        // write-free).
        stats
            .save(&paths.stats_file())
            .with_context(|| "save stats".to_string())?;
    }
    local.last_capture_ts = Some(history::unix_now());
    local
        .save(&paths.state_file())
        .with_context(|| "save state".to_string())?;
    cursors
        .save(&paths.history_state_file())
        .with_context(|| "save cursors".to_string())?;
    compact_if_needed(paths).with_context(|| "compact events".to_string())?;
    compact_usage_log(&hook_log).with_context(|| "compact usage".to_string())?;

    Ok(report)
}

fn hook_key(path: &Path) -> String {
    format!("hook:{}", path.display())
}

/// Decide what to read for one file and return (bytes, updated cursor).
/// Honors `force` and partial-line safety (only complete lines are consumed).
fn read_by_plan(path: &Path, prev: Option<&FileCursor>, force: bool) -> (Vec<u8>, FileCursor) {
    let size = history::file_size(path).unwrap_or(0);
    let mtime = history::mtime_nanos(path).unwrap_or(0);
    let plan = if force {
        Plan::Full
    } else {
        history::capture_plan(prev, size, mtime)
    };
    // On read failure fall back to an empty read and a zero offset, so the next
    // run re-reads (dedup makes that safe).
    let (data, consumed) = match plan {
        Plan::Skip => (Vec::new(), prev.map(|p| p.offset).unwrap_or(0)),
        Plan::Diff { from } => history::read_from(path, from).unwrap_or_default(),
        Plan::Full => history::read_full(path).unwrap_or_default(),
    };
    (
        data,
        FileCursor {
            size,
            offset: consumed,
            mtime_ns: mtime,
        },
    )
}

/// Ingest a foreign history file (copied from another machine) under `host`.
pub fn capture_foreign_file(
    path: &Path,
    kind: &str,
    host: &str,
    paths: &Paths,
) -> Result<IngestReport> {
    paths.ensure_dirs()?;
    let tools = ToolsFile::load(&paths.tools_file())?;
    let mut stats = StatsDb::load(&paths.stats_file())?;
    let (names, aliases) = tool::build_indexes(&tools);
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let events: Vec<Event> = parse_kind(kind, &bytes)
        .into_iter()
        .map(|(ts, cmd)| Event::new(ts, kind, host, cmd))
        .collect();
    // The imported host has no known display name; host_label falls back to the id.
    let rep = apply_events(&mut stats, &events, host, "", &names, &aliases);
    if !events.is_empty() {
        append_events(&paths.events_file(), &events)
            .with_context(|| "append events".to_string())?;
    }
    stats
        .save(&paths.stats_file())
        .with_context(|| "save stats".to_string())?;
    Ok(rep)
}

/// Import a foreign events.log (jsonl) or stats.json (aggregate snapshot).
/// Both imports are idempotent: events dedupe via watermark/raw_cmds, stats
/// merge with per-bucket max.
pub fn import_file(path: &Path, paths: &Paths) -> Result<(usize, usize)> {
    paths.ensure_dirs()?;
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let mut stats = StatsDb::load(&paths.stats_file())?;

    // 1) stats.json — a single JSON object with a non-empty "hosts" map.
    if let Ok(other) = serde_json::from_slice::<StatsDb>(&bytes) {
        if !other.hosts.is_empty() {
            let before = total_tool_entries(&stats);
            merge_max(&mut stats, &other);
            stats
                .save(&paths.stats_file())
                .with_context(|| "save stats".to_string())?;
            let after = total_tool_entries(&stats);
            return Ok((0, after.saturating_sub(before)));
        }
    }

    // 2) events.log — jsonl, parsed line by line (corrupt lines skipped).
    let events = parse_events_lines(&bytes);
    if events.is_empty() {
        anyhow::bail!("no events found in import file (expected events.log jsonl or stats.json)");
    }
    import_events(&events, paths, &mut stats)
}

fn total_tool_entries(stats: &StatsDb) -> usize {
    stats.hosts.values().map(|h| h.tools.len()).sum()
}

fn parse_events_lines(bytes: &[u8]) -> Vec<Event> {
    let mut out = Vec::new();
    for line in bytes.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        if let Ok(e) = serde_json::from_slice::<Event>(line) {
            out.push(e);
        }
    }
    out
}

fn import_events(events: &[Event], paths: &Paths, stats: &mut StatsDb) -> Result<(usize, usize)> {
    let tools = ToolsFile::load(&paths.tools_file())?;
    let (names, aliases) = tool::build_indexes(&tools);
    let mut by_host: BTreeMap<String, Vec<Event>> = BTreeMap::new();
    for e in events {
        let host = if e.host.is_empty() {
            "import".to_string()
        } else {
            e.host.clone()
        };
        by_host.entry(host).or_default().push(e.clone());
    }
    let mut total = 0usize;
    let mut matched = 0usize;
    for (h, evs) in by_host {
        let hostname = stats.host_label(&h);
        let rep = apply_events(stats, &evs, &h, &hostname, &names, &aliases);
        total += evs.len();
        matched += rep.matched;
    }
    if !events.is_empty() {
        append_events(&paths.events_file(), events)?;
    }
    stats
        .save(&paths.stats_file())
        .with_context(|| "save stats".to_string())?;
    Ok((total, matched))
}

/// Parse raw bytes as a given history format into (ts, cmd) pairs.
pub fn parse_kind(kind: &str, bytes: &[u8]) -> Vec<(Option<i64>, String)> {
    let text = history::lossy(bytes);
    match kind {
        "zsh" => history::parse_zsh(&text),
        "bash" => history::parse_bash(&text),
        "fish" => history::parse_fish(&text),
        "hook" => history::parse_hook_log(&text)
            .into_iter()
            .map(|(t, c)| (Some(t), c))
            .collect(),
        _ => history::parse_zsh(&text),
    }
}

/// Compact the durable event log if it exceeds the threshold.
fn compact_if_needed(paths: &Paths) -> Result<()> {
    let events_file = paths.events_file();
    if !events_file.exists() {
        return Ok(());
    }
    let bytes = std::fs::read(&events_file)?;
    let lines = bytes.iter().filter(|&&b| b == b'\n').count();
    if lines > COMPACT_THRESHOLD {
        crate::store::compact_events(&events_file, COMPACT_KEEP)?;
    }
    Ok(())
}

/// Bound the hook inbox: when it exceeds the threshold, keep the tail.
/// Safe because the hook appends with O_APPEND semantics.
fn compact_usage_log(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let bytes = std::fs::read(path)?;
    let lines = bytes.iter().filter(|&&b| b == b'\n').count();
    if lines > COMPACT_THRESHOLD {
        let keep = COMPACT_KEEP;
        let mut out = Vec::new();
        let mut seen = 0usize;
        let skip = lines - keep;
        for line in bytes.split(|&b| b == b'\n') {
            if line.is_empty() {
                continue;
            }
            if seen < skip {
                seen += 1;
                continue;
            }
            out.extend_from_slice(line);
            out.push(b'\n');
        }
        std::fs::write(path, out)?;
    }
    Ok(())
}

/// Stable host id: ZUSAGE_HOST_ID override, machine id, or hostname fallback.
pub fn detect_host_id() -> String {
    if let Ok(v) = std::env::var("ZUSAGE_HOST_ID") {
        if !v.is_empty() {
            return v;
        }
    }
    let machine_id = read_machine_id();
    crate::util::compute_host_id(machine_id.as_deref(), &hostname())
}

fn read_machine_id() -> Option<String> {
    for p in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
        if let Ok(s) = std::fs::read_to_string(p) {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    // macOS: one-time ioreg lookup (cached afterwards by the caller).
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("ioreg")
            .args(["-rd1", "-c", "IOPlatformExpertDevice"])
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                for line in text.lines() {
                    if let Some(idx) = line.find("IOPlatformUUID") {
                        let rest = &line[idx..];
                        if let Some(eq) = rest.find('=') {
                            let v = rest[eq + 1..].trim().trim_matches('"').to_string();
                            if !v.is_empty() {
                                return Some(v);
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

pub fn hostname() -> String {
    std::env::var("ZUSAGE_HOSTNAME")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "unknown".to_string())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Source, Tool};

    fn temp_paths() -> (tempfile::TempDir, Paths) {
        let t = tempfile::TempDir::new().unwrap();
        let paths = Paths::sandbox(t.path().join("data"), t.path().join("home"));
        paths.ensure_dirs().unwrap();
        (t, paths)
    }

    fn seed_tools(paths: &Paths, names: &[&str]) {
        let mut tf = ToolsFile::new();
        for n in names {
            tf.tools.push(Tool {
                name: n.to_string(),
                source: Some(Source::Manual),
                path: None,
                added_at: None,
                alias_of: None,
            });
        }
        tf.save(&paths.tools_file()).unwrap();
    }

    #[test]
    fn parse_kind_dispatches() {
        assert_eq!(
            parse_kind("zsh", b": 1:2;git status\n"),
            vec![(Some(1), "git status".to_string())]
        );
        assert_eq!(
            parse_kind("bash", b"#1\ngit status\n"),
            vec![(Some(1), "git status".to_string())]
        );
        assert_eq!(
            parse_kind("fish", b"- cmd: ls\n  when: 1\n"),
            vec![(Some(1), "ls".to_string())]
        );
        assert_eq!(
            parse_kind("hook", b"1\tls\n"),
            vec![(Some(1), "ls".to_string())]
        );
        assert_eq!(
            parse_kind("unknown", b": 1:2;x\n"),
            vec![(Some(1), "x".to_string())]
        );
        // binary garbage must not panic and yields at most one lossy entry
        let got = parse_kind("zsh", b"\xff\xfe");
        assert!(got.len() <= 1, "{got:?}");
    }

    #[test]
    fn capture_local_end_to_end() {
        let (_t, paths) = temp_paths();
        seed_tools(&paths, &["git", "rg", "ls"]);
        std::fs::write(
            paths.home.join(".zsh_history"),
            ": 1:1;git status\n: 2:1;rg foo\n",
        )
        .unwrap();
        let mut local = LocalState::new();
        local.host_id = "h-test".into();
        local.hostname = "testhost".into();
        local.save(&paths.state_file()).unwrap();
        let rep = capture_local(&paths, false).unwrap();
        assert_eq!(rep.host_id, "h-test");
        assert_eq!(rep.events_ingested, 2);
        assert_eq!(rep.matched, 2);
        assert_eq!(rep.tools_known, 3);
        assert_eq!(rep.recent["git"].len(), 1);
        let stats = StatsDb::load(&paths.stats_file()).unwrap();
        assert_eq!(stats.tool_total(&[], "git"), 1);
        assert_eq!(stats.tool_total(&[], "rg"), 1);
        let evs = crate::store::read_events(&paths.events_file()).unwrap();
        assert_eq!(evs.len(), 2);
        let local = LocalState::load(&paths.state_file()).unwrap();
        assert_eq!(local.host_id, "h-test");
        assert!(local.last_capture_ts.is_some());
        // second run: diff read finds nothing new
        let rep2 = capture_local(&paths, false).unwrap();
        assert_eq!(rep2.events_ingested, 0);
        assert_eq!(rep2.files_read, 0);
        let stats2 = StatsDb::load(&paths.stats_file()).unwrap();
        assert_eq!(stats2.tool_total(&[], "git"), 1);
    }

    #[test]
    fn capture_local_diff_only_appends() {
        let (_t, paths) = temp_paths();
        seed_tools(&paths, &["git"]);
        std::fs::write(paths.home.join(".zsh_history"), ": 1:1;git a\n").unwrap();
        capture_local(&paths, false).unwrap();
        // grow the history file with new events
        std::fs::write(
            paths.home.join(".zsh_history"),
            ": 1:1;git a\n: 2:1;git b\n: 3:1;git c\n",
        )
        .unwrap();
        let rep = capture_local(&paths, false).unwrap();
        assert_eq!(rep.events_ingested, 2);
        let stats = StatsDb::load(&paths.stats_file()).unwrap();
        assert_eq!(stats.tool_total(&[], "git"), 3);
    }

    #[test]
    fn capture_local_truncation_full_reread_no_double_count() {
        let (_t, paths) = temp_paths();
        seed_tools(&paths, &["git"]);
        std::fs::write(
            paths.home.join(".zsh_history"),
            ": 1:1;git a\n: 2:1;git b\n: 3:1;git c\n",
        )
        .unwrap();
        capture_local(&paths, false).unwrap();
        // history rotated: file now only holds the last two entries
        std::fs::write(
            paths.home.join(".zsh_history"),
            ": 2:1;git b\n: 3:1;git c\n: 4:1;git d\n",
        )
        .unwrap();
        let rep = capture_local(&paths, false).unwrap();
        assert_eq!(rep.skipped, 2); // b and c deduped via watermark
        assert_eq!(rep.matched, 1); // only d is new
        let stats = StatsDb::load(&paths.stats_file()).unwrap();
        assert_eq!(stats.tool_total(&[], "git"), 4);
    }

    #[test]
    fn capture_local_hook_log_and_backfill() {
        let (_t, paths) = temp_paths();
        seed_tools(&paths, &["git"]);
        std::fs::write(paths.home.join(".zsh_history"), ": 100:1;git old\n").unwrap();
        std::fs::create_dir_all(paths.usage_log().parent().unwrap()).unwrap();
        std::fs::write(paths.usage_log(), "200\tgit new\n").unwrap();
        let mut local = LocalState::new();
        local.host_id = "h-x".into();
        local.hook_installed_ts = Some(150); // history < 150 is backfilled
        local.save(&paths.state_file()).unwrap();

        let rep = capture_local(&paths, false).unwrap();
        assert_eq!(rep.matched, 2);
        let stats = StatsDb::load(&paths.stats_file()).unwrap();
        assert_eq!(stats.tool_total(&[], "git"), 2);
    }

    #[test]
    fn capture_local_hook_inference_from_log() {
        let (_t, paths) = temp_paths();
        seed_tools(&paths, &["git"]);
        std::fs::create_dir_all(paths.usage_log().parent().unwrap()).unwrap();
        std::fs::write(paths.usage_log(), "500\tgit status\n").unwrap();
        let mut local = LocalState::new();
        local.host_id = "h-x".into();
        local.save(&paths.state_file()).unwrap();
        capture_local(&paths, false).unwrap();
        let local = LocalState::load(&paths.state_file()).unwrap();
        assert_eq!(local.hook_installed_ts, Some(500));
    }

    #[test]
    fn capture_local_auto_discovers_aliases() {
        let (_t, paths) = temp_paths();
        seed_tools(&paths, &["git"]);
        // rc file with an alias for git, and a history using the alias
        std::fs::write(paths.home.join(".zshrc"), "alias gs='git status'\n").unwrap();
        std::fs::write(paths.home.join(".zsh_history"), ": 1:1;gs\n: 2:1;git log\n").unwrap();
        let mut local = LocalState::new();
        local.host_id = "h-test".into();
        local.save(&paths.state_file()).unwrap();
        let rep = capture_local(&paths, false).unwrap();
        assert_eq!(rep.matched, 2); // gs -> git + git
        let stats = StatsDb::load(&paths.stats_file()).unwrap();
        assert_eq!(stats.tool_total(&[], "git"), 2);
        // the alias entry is persisted in the registry (invisible as a row)
        let reg = ToolsFile::load(&paths.tools_file()).unwrap();
        let gs = reg.tools.iter().find(|t| t.name == "gs").unwrap();
        assert_eq!(gs.alias_of.as_deref(), Some("git"));
        assert_eq!(gs.source, None);
        // removing the alias from the rc removes it from the registry
        std::fs::write(paths.home.join(".zshrc"), "\n").unwrap();
        capture_local(&paths, false).unwrap();
        let reg2 = ToolsFile::load(&paths.tools_file()).unwrap();
        assert!(reg2.tools.iter().all(|t| t.name != "gs"));
    }

    #[test]
    fn capture_local_untimestamped_dedup_across_runs() {
        let (_t, paths) = temp_paths();
        seed_tools(&paths, &["ls"]);
        std::fs::write(paths.home.join(".bash_history"), "ls -la\nls -la\n").unwrap();
        let rep = capture_local(&paths, false).unwrap();
        assert_eq!(rep.matched, 1); // deduped inside one run
        let rep2 = capture_local(&paths, true).unwrap();
        assert_eq!(rep2.matched, 0); // force re-read still deduped
        let stats = StatsDb::load(&paths.stats_file()).unwrap();
        assert_eq!(stats.tool_total(&[], "ls"), 1);
    }

    #[test]
    fn capture_foreign_file_counts() {
        let (_t, paths) = temp_paths();
        seed_tools(&paths, &["git", "rg"]);
        let f = paths.data_dir.join("foreign.zsh_history");
        std::fs::write(&f, ": 10:1;git status\n: 11:1;rg x\n: 12:1;git add .\n").unwrap();
        let rep = capture_foreign_file(&f, "zsh", "h-foreign", &paths).unwrap();
        assert_eq!(rep.matched, 3);
        let stats = StatsDb::load(&paths.stats_file()).unwrap();
        assert_eq!(stats.tool_total(&[], "git"), 2);
        assert_eq!(stats.tool_total(&["h-foreign".to_string()], "rg"), 1);
        // idempotent re-import
        let rep2 = capture_foreign_file(&f, "zsh", "h-foreign", &paths).unwrap();
        assert_eq!(rep2.matched, 0);
    }

    #[test]
    fn import_events_log_cross_machine() {
        let (_t, paths) = temp_paths();
        seed_tools(&paths, &["git"]);
        let foreign = paths.data_dir.join("foreign-events.log");
        let evs = vec![
            Event::new(Some(5), "hook", "h-machine2", "git status"),
            Event::new(Some(6), "hook", "h-machine2", "git status"),
        ];
        append_events(&foreign, &evs).unwrap();
        let (total, matched) = import_file(&foreign, &paths).unwrap();
        assert_eq!(total, 2);
        assert_eq!(matched, 2);
        let stats = StatsDb::load(&paths.stats_file()).unwrap();
        assert_eq!(stats.tool_total(&[], "git"), 2);
        assert_eq!(stats.tool_total(&["h-machine2".to_string()], "git"), 2);
        // idempotent
        let (total2, matched2) = import_file(&foreign, &paths).unwrap();
        assert_eq!(total2, 2);
        assert_eq!(matched2, 0);
    }

    #[test]
    fn import_events_empty_host_uses_import_tag() {
        let (_t, paths) = temp_paths();
        seed_tools(&paths, &["git"]);
        let foreign = paths.data_dir.join("legacy.log");
        append_events(&foreign, &[Event::new(Some(5), "zsh", "", "git status")]).unwrap();
        let (total, matched) = import_file(&foreign, &paths).unwrap();
        assert_eq!((total, matched), (1, 1));
        let stats = StatsDb::load(&paths.stats_file()).unwrap();
        assert_eq!(stats.tool_total(&["import".to_string()], "git"), 1);
    }

    #[test]
    fn import_stats_json_merges_idempotently() {
        let (_t, paths) = temp_paths();
        seed_tools(&paths, &["git"]);
        let mut foreign = StatsDb::new();
        foreign
            .tool_mut("h-m3", "m3", "git")
            .days
            .insert("2025-07-01".into(), 9);
        let f = paths.data_dir.join("foreign-stats.json");
        foreign.save(&f).unwrap();
        let (_, added) = import_file(&f, &paths).unwrap();
        assert!(added >= 1);
        let stats = StatsDb::load(&paths.stats_file()).unwrap();
        assert_eq!(stats.tool_total(&["h-m3".to_string()], "git"), 9);
        // importing again adds nothing new
        let (_, added2) = import_file(&f, &paths).unwrap();
        assert_eq!(added2, 0);
    }

    #[test]
    fn import_garbage_and_missing_fail() {
        let (_t, paths) = temp_paths();
        let f = paths.data_dir.join("garbage");
        std::fs::write(&f, "not json at all").unwrap();
        assert!(import_file(&f, &paths).is_err());
        assert!(import_file(&paths.data_dir.join("nope"), &paths).is_err());
        // valid json but not stats/events -> error
        let f2 = paths.data_dir.join("j.json");
        std::fs::write(&f2, "{\"x\": 1}").unwrap();
        assert!(import_file(&f2, &paths).is_err());
    }

    #[test]
    fn detect_host_id_override_and_fallback() {
        let _g = crate::testutil::env_lock();
        std::env::set_var("ZUSAGE_HOST_ID", "custom-id");
        assert_eq!(detect_host_id(), "custom-id");
        std::env::remove_var("ZUSAGE_HOST_ID");
        let id = detect_host_id();
        assert!(id.starts_with("h-") || id.starts_with("m-"));
    }

    #[test]
    fn hostname_override() {
        let _g = crate::testutil::env_lock();
        std::env::set_var("ZUSAGE_HOSTNAME", "work");
        assert_eq!(hostname(), "work");
        std::env::remove_var("ZUSAGE_HOSTNAME");
        assert!(!hostname().is_empty());
    }

    #[test]
    fn events_log_compaction_triggered() {
        let (_t, paths) = temp_paths();
        seed_tools(&paths, &["git"]);
        let mut evs = Vec::new();
        for i in 0..(COMPACT_THRESHOLD + 10) {
            evs.push(Event::new(Some(i as i64), "hook", "h-x", "git status"));
        }
        append_events(&paths.events_file(), &evs).unwrap();
        capture_local(&paths, false).unwrap();
        let remaining = crate::store::read_events(&paths.events_file())
            .unwrap()
            .len();
        assert!(remaining <= COMPACT_KEEP + 10, "remaining={remaining}");
    }

    #[test]
    fn usage_log_compaction_triggered() {
        let (_t, paths) = temp_paths();
        seed_tools(&paths, &["git"]);
        let log = paths.usage_log();
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let mut content = String::new();
        for i in 0..(COMPACT_THRESHOLD + 10) {
            content.push_str(&format!("{i}\tgit status\n"));
        }
        std::fs::write(&log, content).unwrap();
        capture_local(&paths, false).unwrap();
        let lines = std::fs::read(&log)
            .unwrap()
            .iter()
            .filter(|&&b| b == b'\n')
            .count();
        assert!(lines <= COMPACT_KEEP + 10, "lines={lines}");
    }

    #[test]
    fn read_by_plan_handles_all_plans() {
        let t = tempfile::TempDir::new().unwrap();
        let p = t.path().join("h");
        std::fs::write(&p, "a\nb\nc\n").unwrap();
        // no prev -> full
        let (data, cur) = read_by_plan(&p, None, false);
        assert_eq!(history::lossy(&data), "a\nb\nc\n");
        assert_eq!(cur.offset, 6);
        // same state -> skip
        let (data, _) = read_by_plan(&p, Some(&cur), false);
        assert!(data.is_empty());
        // grew -> diff
        std::fs::write(&p, "a\nb\nc\nd\n").unwrap();
        let (data, cur2) = read_by_plan(&p, Some(&cur), false);
        assert_eq!(history::lossy(&data), "d\n");
        assert_eq!(cur2.offset, 8);
        // force -> full
        let (data, cur3) = read_by_plan(&p, Some(&cur2), true);
        assert_eq!(history::lossy(&data), "a\nb\nc\nd\n");
        assert_eq!(cur3.offset, 8);
        // truncated -> full (dedup handles the rest)
        std::fs::write(&p, "c\nd\n").unwrap();
        let (data, cur4) = read_by_plan(&p, Some(&cur3), false);
        assert_eq!(history::lossy(&data), "c\nd\n");
        assert_eq!(cur4.offset, 4);
    }
}
