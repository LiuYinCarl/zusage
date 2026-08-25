//! Precise benchmarks for the hot paths (run with `cargo bench`).
//!
//! These measure with statistical rigor; the coarse budgets in `tests/perf.rs`
//! are the CI gate, this is the profiler's tool.

use std::collections::{HashMap, HashSet};

use criterion::{black_box, criterion_group, criterion_main, Criterion};
use zusage::capture::capture_local;
use zusage::history::{parse_bash, parse_fish, parse_hook_log, parse_zsh};
use zusage::stats::apply_events;
use zusage::store::{Event, Paths, Source, StatsDb, Tool, ToolsFile};
use zusage::util::matched_tools;

fn gen_zsh(n: usize) -> String {
    let mut s = String::new();
    for i in 0..n {
        s.push_str(&format!(": {}:1;git status {i}\n", 1700000000 + i as i64));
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

fn bench_parse_zsh(c: &mut Criterion) {
    let input = gen_zsh(100_000);
    c.bench_function("parse_zsh_100k", |b| {
        b.iter(|| parse_zsh(black_box(&input)).len())
    });
}

fn bench_parse_bash(c: &mut Criterion) {
    let input = (0..100_000)
        .map(|i| format!("#{}\ngit status {i}\n", 1700000000 + i))
        .collect::<String>();
    c.bench_function("parse_bash_100k", |b| {
        b.iter(|| parse_bash(black_box(&input)).len())
    });
}

fn bench_parse_fish(c: &mut Criterion) {
    let input = (0..50_000)
        .map(|i| format!("- cmd: git status {i}\n  when: {}\n", 1700000000 + i))
        .collect::<String>();
    c.bench_function("parse_fish_50k", |b| {
        b.iter(|| parse_fish(black_box(&input)).len())
    });
}

fn bench_parse_hook(c: &mut Criterion) {
    let input = (0..100_000)
        .map(|i| format!("{}\tgit status {i}\n", 1700000000 + i))
        .collect::<String>();
    c.bench_function("parse_hook_log_100k", |b| {
        b.iter(|| parse_hook_log(black_box(&input)).len())
    });
}

fn bench_matching(c: &mut Criterion) {
    let names: HashSet<String> = ["git", "rg", "cargo", "ls", "brew"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let aliases: HashMap<String, String> = [("gs", "git"), ("ll", "ls")]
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
    c.bench_function("matched_tools_100k", |b| {
        b.iter(|| {
            cmds.iter()
                .map(|cmd| matched_tools(cmd, &names, &aliases).len())
                .sum::<usize>()
        })
    });
}

fn bench_apply(c: &mut Criterion) {
    let events = gen_events(50_000);
    let names: HashSet<String> = ["git"].iter().map(|s| s.to_string()).collect();
    let aliases: HashMap<String, String> = HashMap::new();
    c.bench_function("apply_events_50k", |b| {
        b.iter(|| {
            let mut db = StatsDb::new();
            apply_events(&mut db, &events, "h-bench", "bench", &names, &aliases).matched
        })
    });
}

fn bench_capture_idle(c: &mut Criterion) {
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
    tf.save(&paths.tools_file()).unwrap();
    std::fs::write(paths.home.join(".zsh_history"), gen_zsh(10_000)).unwrap();
    capture_local(&paths, false).unwrap(); // warm up + capture cursors
    c.bench_function("capture_idle_no_changes", |b| {
        b.iter(|| capture_local(&paths, false).unwrap().events_ingested)
    });
}

fn bench_tool_roundtrip(c: &mut Criterion) {
    let t = tempfile::TempDir::new().unwrap();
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
    let file = t.path().join("tools.json");
    c.bench_function("tools_json_save_load_200", |b| {
        b.iter(|| {
            tf.save(&file).unwrap();
            let loaded = ToolsFile::load(&file).unwrap();
            black_box(loaded.tools.len())
        })
    });
}

criterion_group!(
    benches,
    bench_parse_zsh,
    bench_parse_bash,
    bench_parse_fish,
    bench_parse_hook,
    bench_matching,
    bench_apply,
    bench_capture_idle,
    bench_tool_roundtrip,
);
criterion_main!(benches);
