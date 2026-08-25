//! Performance regression tests.
//!
//! These exercise the hot paths at realistic scale (100k-line histories, tens
//! of thousands of events) and fail if throughput degrades badly. Thresholds
//! are deliberately loose (≈10x the measured budget) so slow CI runners do not
//! flake, while still catching algorithmic regressions. Run `cargo bench` for
//! precise criterion measurements.

use std::time::{Duration, Instant};

use zusage::capture::capture_local;
use zusage::history::{parse_bash, parse_fish, parse_hook_log, parse_zsh};
use zusage::stats::apply_events;
use zusage::store::{Event, Paths, Source, StatsDb, Tool, ToolsFile};
use zusage::tool;
use zusage::ui::App;
use zusage::util::matched_tools;

fn timed<F: FnOnce() -> T, T>(name: &str, budget: Duration, f: F) -> T {
    let start = Instant::now();
    let out = f();
    let elapsed = start.elapsed();
    assert!(
        elapsed < budget,
        "{name} took {elapsed:?}, budget was {budget:?}"
    );
    println!("{name}: {elapsed:?}");
    out
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

const ZSH_LINE: &str = ": 1700000000:1;git status\n";
const BASH_LINE: &str = "#1700000000\ngit status\n";
const HOOK_LINE: &str = "1700000000\tgit status\n";
const FISH_ENTRY: &str = "- cmd: git status\n  when: 1700000000\n";

fn gen_zsh(n: usize) -> String {
    let mut s = String::with_capacity(n * ZSH_LINE.len() + 64);
    for i in 0..n {
        s.push_str(&format!(": {}:1;git status {i}\n", 1700000000 + i as i64));
    }
    s
}
fn gen_bash(n: usize) -> String {
    let mut s = String::with_capacity(n * BASH_LINE.len() * 2 + 64);
    for i in 0..n {
        s.push_str(&format!("#{}\ngit status {i}\n", 1700000000 + i as i64));
    }
    s
}
fn gen_hook(n: usize) -> String {
    let mut s = String::with_capacity(n * HOOK_LINE.len() + 64);
    for i in 0..n {
        s.push_str(&format!("{}\tgit status {i}\n", 1700000000 + i as i64));
    }
    s
}
fn gen_fish(n: usize) -> String {
    let mut s = String::with_capacity(n * FISH_ENTRY.len() + 64);
    for i in 0..n {
        s.push_str(&format!(
            "- cmd: git status {i}\n  when: {}\n",
            1700000000 + i as i64
        ));
    }
    s
}

fn gen_events(n: usize) -> Vec<Event> {
    (0..n)
        .map(|i| {
            Event::new(
                Some(1700000000 + i as i64),
                "zsh",
                "h-bench",
                format!("git status {i}"),
            )
        })
        .collect()
}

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

// ---------------------------------------------------------------------------
// Parsers (the capture hot path)
// ---------------------------------------------------------------------------

#[test]
fn perf_parse_zsh_100k() {
    let input = gen_zsh(100_000);
    timed("parse_zsh 100k lines", Duration::from_millis(1000), || {
        let parsed = parse_zsh(&input);
        assert_eq!(parsed.len(), 100_000);
    });
}

#[test]
fn perf_parse_bash_100k() {
    let input = gen_bash(100_000);
    timed("parse_bash 100k lines", Duration::from_millis(1000), || {
        let parsed = parse_bash(&input);
        assert_eq!(parsed.len(), 100_000);
    });
}

#[test]
fn perf_parse_fish_50k() {
    let input = gen_fish(50_000);
    timed(
        "parse_fish 50k entries",
        Duration::from_millis(1000),
        || {
            let parsed = parse_fish(&input);
            assert_eq!(parsed.len(), 50_000);
        },
    );
}

#[test]
fn perf_parse_hook_100k() {
    let input = gen_hook(100_000);
    timed(
        "parse_hook_log 100k lines",
        Duration::from_millis(1000),
        || {
            let parsed = parse_hook_log(&input);
            assert_eq!(parsed.len(), 100_000);
        },
    );
}

// ---------------------------------------------------------------------------
// Matching + aggregation
// ---------------------------------------------------------------------------

#[test]
fn perf_matched_tools_100k_commands() {
    let names: std::collections::HashSet<String> = ["git", "rg", "cargo", "ls", "brew"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let aliases: std::collections::HashMap<String, String> = [("gs", "git"), ("ll", "ls")]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let cmds: Vec<String> = (0..100_000)
        .map(|i| match i % 5 {
            0 => format!("git status {i}"),
            1 => format!("gs -b feat/{i}"),
            2 => format!("rg pattern{i} | git log"),
            3 => format!("ll -la /tmp/{i}"),
            _ => format!("cargo build {i}"),
        })
        .collect();
    timed(
        "matched_tools 100k commands",
        Duration::from_millis(2000),
        || {
            let mut hits = 0usize;
            for c in &cmds {
                hits += matched_tools(c, &names, &aliases).len();
            }
            assert!(hits >= 100_000, "hits={hits}");
        },
    );
}

#[test]
fn perf_apply_events_50k() {
    let mut db = StatsDb::new();
    let names: std::collections::HashSet<String> = ["git"].iter().map(|s| s.to_string()).collect();
    let aliases: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let events = gen_events(50_000);
    timed(
        "apply_events 50k events",
        Duration::from_millis(2000),
        || {
            let rep = apply_events(&mut db, &events, "h-bench", "bench", &names, &aliases);
            assert_eq!(rep.matched, 50_000);
        },
    );
    assert_eq!(db.tool_total(&[], "git"), 50_000);
}

#[test]
fn perf_full_capture_100k_line_history() {
    let (_t, paths) = temp_paths();
    seed_tools(&paths, &["git", "rg"]);
    let history = gen_zsh(100_000);
    std::fs::write(paths.home.join(".zsh_history"), &history).unwrap();
    timed(
        "capture_local full re-read of 100k-line history",
        Duration::from_millis(2000),
        || {
            let rep = capture_local(&paths, false).unwrap();
            assert_eq!(rep.matched, 100_000);
        },
    );
    // a second run sees nothing new and must be fast
    timed(
        "capture_local idle (no changes)",
        Duration::from_millis(500),
        || {
            let rep = capture_local(&paths, false).unwrap();
            assert_eq!(rep.events_ingested, 0);
        },
    );
}

#[test]
fn perf_incremental_diff_small() {
    let (_t, paths) = temp_paths();
    seed_tools(&paths, &["git"]);
    std::fs::write(paths.home.join(".zsh_history"), gen_zsh(1000)).unwrap();
    capture_local(&paths, false).unwrap();
    // grow by a few lines: only the diff must be read
    std::fs::write(
        paths.home.join(".zsh_history"),
        format!("{}{}", gen_zsh(1000), gen_zsh(50)),
    )
    .unwrap();
    timed(
        "capture_local 50-line diff",
        Duration::from_millis(500),
        || {
            let rep = capture_local(&paths, false).unwrap();
            assert_eq!(rep.events_ingested, 50);
        },
    );
}

// ---------------------------------------------------------------------------
// Discovery, event log, TUI frame
// ---------------------------------------------------------------------------

#[test]
fn perf_scan_bin_dir_2000_files() {
    let t = tempfile::TempDir::new().unwrap();
    let dir = t.path().join("bin");
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..2000 {
        let p = dir.join(format!("tool-{i}"));
        std::fs::write(&p, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    timed(
        "scan_bin_dir 2000 executables",
        Duration::from_millis(500),
        || {
            let found = tool::scan_bin_dir(&dir, Source::Brew);
            assert_eq!(found.len(), 2000);
        },
    );
}

#[test]
fn perf_events_log_append_read_compact() {
    let t = tempfile::TempDir::new().unwrap();
    let path = t.path().join("events.log");
    let events = gen_events(20_000);
    timed("append_events 20k", Duration::from_secs(1), || {
        zusage::store::append_events(&path, &events).unwrap();
    });
    timed("read_events 20k", Duration::from_secs(1), || {
        let read = zusage::store::read_events(&path).unwrap();
        assert_eq!(read.len(), 20_000);
    });
    timed("compact_events 20k -> 10k", Duration::from_secs(1), || {
        let kept = zusage::store::compact_events(&path, 10_000).unwrap();
        assert_eq!(kept, 10_000);
    });
}

#[test]
fn perf_tui_render_frame() {
    let (_t, paths) = temp_paths();
    seed_tools(&paths, &["git", "rg", "cargo", "ls"]);
    std::fs::write(
        paths.home.join(".zsh_history"),
        (0..500)
            .map(|i| format!(": {}:1;git status {i}\n", 1700000000 + i))
            .collect::<String>(),
    )
    .unwrap();
    let mut app = App::new(paths, false).unwrap();
    let backend = ratatui::backend::TestBackend::new(120, 40);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    timed(
        "TUI list frame (120x40)",
        Duration::from_millis(200),
        || {
            for _ in 0..10 {
                terminal.draw(|f| app.render(f)).unwrap();
            }
        },
    );
    // detail view with charts
    app.handle_key(crossterm::event::KeyCode::Enter.into());
    timed(
        "TUI detail frame (120x40)",
        Duration::from_millis(200),
        || {
            for _ in 0..10 {
                terminal.draw(|f| app.render(f)).unwrap();
            }
        },
    );
}

// ---------------------------------------------------------------------------
// Storage round-trips used by every command
// ---------------------------------------------------------------------------

#[test]
fn perf_state_roundtrip_200_tools() {
    let (_t, paths) = temp_paths();
    let mut tf = ToolsFile::new();
    for i in 0..200 {
        tf.tools.push(Tool {
            name: format!("tool-{i}"),
            source: Some(Source::Brew),
            path: Some(format!("/opt/homebrew/bin/tool-{i}")),
            added_at: None,
            alias_of: None,
        });
    }
    let file = paths.tools_file();
    timed(
        "tools.json save+load 200 tools",
        Duration::from_millis(200),
        || {
            tf.save(&file).unwrap();
            let loaded = ToolsFile::load(&file).unwrap();
            assert_eq!(loaded.tools.len(), 200);
        },
    );
}
