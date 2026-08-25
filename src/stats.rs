//! Aggregation of captured events into per-host per-tool statistics:
//! daily buckets, hour-of-day / weekday distributions, untimestamped counts,
//! and watermark-based deduplication (so full re-reads and re-imports never
//! double count).

use std::collections::{BTreeMap, HashMap};

use chrono::{Datelike, Local, TimeZone, Timelike};

use crate::store::{Event, StatsDb, ToolStats};

/// Result of applying a batch of events.
#[derive(Debug, Default, Clone)]
pub struct IngestReport {
    /// Total events processed (after dedup).
    pub events: usize,
    /// Events that matched at least one known tool.
    pub matched: usize,
    /// Events skipped as duplicates (ts <= watermark or already-known raw cmd).
    pub skipped: usize,
    /// Recent commands per tool (bounded), for the TUI detail view.
    pub recent: BTreeMap<String, Vec<(Option<i64>, String)>>,
}

const RECENT_CAP: usize = 200;

/// Apply `events` to `db` under the given host, matching against the tool
/// indexes. Events whose timestamp is at or below the per-tool watermark are
/// skipped; untimestamped events are deduplicated through `raw_cmds`.
pub fn apply_events(
    db: &mut StatsDb,
    events: &[Event],
    host: &str,
    hostname: &str,
    names: &std::collections::HashSet<String>,
    aliases: &HashMap<String, String>,
) -> IngestReport {
    let mut report = IngestReport::default();
    // Snapshot the watermark per tool at batch start: dedup is against the
    // pre-batch watermark so several events sharing one timestamp within a
    // batch all count, while re-importing the same batch stays idempotent.
    let mut initial_watermark: HashMap<String, Option<i64>> = HashMap::new();
    for ev in events {
        report.events += 1;
        let matched = crate::util::matched_tools(&ev.cmd, names, aliases);
        if matched.is_empty() {
            continue;
        }
        for tool in &matched {
            let duplicate = match ev.ts {
                Some(ts) => {
                    let w = *initial_watermark.entry(tool.clone()).or_insert_with(|| {
                        db.hosts
                            .get(host)
                            .and_then(|h| h.tools.get(tool))
                            .and_then(|t| t.watermark)
                    });
                    w.map(|w| ts <= w).unwrap_or(false)
                }
                None => {
                    let dup = db
                        .hosts
                        .get(host)
                        .and_then(|h| h.tools.get(tool))
                        .map(|t| t.raw_cmds.contains_key(&ev.cmd))
                        .unwrap_or(false);
                    dup
                }
            };
            if duplicate {
                report.skipped += 1;
                continue;
            }
            let stats = db.tool_mut(host, hostname, tool);
            ingest_one(stats, ev);
            report.matched += 1;
            let recent = report.recent.entry(tool.clone()).or_default();
            if recent.len() < RECENT_CAP {
                recent.push((ev.ts, ev.cmd.clone()));
            }
        }
    }
    report
}

/// Merge a single event into one tool's stats (no dedup — caller checks).
fn ingest_one(stats: &mut ToolStats, ev: &Event) {
    match ev.ts {
        Some(ts) => {
            if stats.watermark.map(|w| ts > w).unwrap_or(true) {
                stats.watermark = Some(ts);
            }
            let (date, hour, weekday) = bucket(ts);
            *stats.days.entry(date).or_insert(0) += 1;
            if let Some(h) = stats.hours.get_mut(hour) {
                *h += 1;
            }
            if let Some(w) = stats.weekdays.get_mut(weekday) {
                *w += 1;
            }
            stats.last_used = Some(iso(ts));
        }
        None => {
            stats.raw_count += 1;
            *stats.raw_cmds.entry(ev.cmd.clone()).or_insert(0) += 1;
            stats.last_command = Some(ev.cmd.clone());
        }
    }
    if stats.first_seen.is_none() {
        stats.first_seen = Some(ev.ts.map(iso).unwrap_or_else(|| "unknown".to_string()));
    }
    if ev.ts.is_some() {
        stats.last_command = Some(ev.cmd.clone());
    }
}

/// Split an epoch into (date "YYYY-MM-DD", hour 0-23, weekday 0-6 Mon..Sun)
/// in local time.
pub fn bucket(ts: i64) -> (String, usize, usize) {
    let dt = Local.timestamp_opt(ts, 0).single().unwrap_or_else(|| {
        // Deterministic fallback for out-of-range timestamps.
        Local
            .with_ymd_and_hms(1970, 1, 1, 0, 0, 0)
            .single()
            .unwrap()
    });
    let date = dt.format("%Y-%m-%d").to_string();
    let hour = dt.hour() as usize;
    // chrono: 0 = Mon ... 6 = Sun
    let weekday = dt.weekday().num_days_from_monday() as usize;
    (date, hour, weekday)
}

fn iso(ts: i64) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ts.to_string())
}

/// Merge a foreign stats database (e.g. copied stats.json) into `db` with
/// per-bucket max semantics — idempotent across repeated imports.
pub fn merge_max(db: &mut StatsDb, other: &StatsDb) {
    for (host, oh) in &other.hosts {
        let hostname = oh.hostname.clone();
        for (tool, ost) in &oh.tools {
            let dst = db.tool_mut(host, &hostname, tool);
            for (day, &n) in &ost.days {
                let e = dst.days.entry(day.clone()).or_insert(0);
                *e = (*e).max(n);
            }
            for (i, &n) in ost.hours.iter().enumerate() {
                if i < dst.hours.len() {
                    dst.hours[i] = dst.hours[i].max(n);
                }
            }
            for (i, &n) in ost.weekdays.iter().enumerate() {
                if i < dst.weekdays.len() {
                    dst.weekdays[i] = dst.weekdays[i].max(n);
                }
            }
            dst.raw_count = dst.raw_count.max(ost.raw_count);
            for (cmd, &n) in &ost.raw_cmds {
                let e = dst.raw_cmds.entry(cmd.clone()).or_insert(0);
                *e = (*e).max(n);
            }
            if dst
                .watermark
                .map(|w| ost.watermark.unwrap_or(0) > w)
                .unwrap_or(true)
            {
                if let Some(w) = ost.watermark {
                    dst.watermark = Some(w);
                }
            }
            if ost.first_seen.is_some() && dst.first_seen.is_none() {
                dst.first_seen = ost.first_seen.clone();
            }
            if ost.last_used.is_some() {
                dst.last_used = ost.last_used.clone();
            }
            if ost.last_command.is_some() {
                dst.last_command = ost.last_command.clone();
            }
        }
    }
}

/// Daily timeline for a tool across (optionally filtered) hosts, as
/// `(date, count)` sorted by date, covering only days with data.
pub fn daily_series(db: &StatsDb, hosts: &[String], tool: &str) -> Vec<(String, u32)> {
    let mut map: BTreeMap<String, u32> = BTreeMap::new();
    for (hid, h) in &db.hosts {
        if !hosts.is_empty() && !hosts.iter().any(|f| f == hid) {
            continue;
        }
        if let Some(t) = h.tools.get(tool) {
            for (d, &n) in &t.days {
                *map.entry(d.clone()).or_insert(0) += n;
            }
        }
    }
    map.into_iter().collect()
}

/// Hour-of-day distribution (24) summed across hosts.
pub fn hour_series(db: &StatsDb, hosts: &[String], tool: &str) -> Vec<u32> {
    let mut out = vec![0u32; 24];
    for (hid, h) in &db.hosts {
        if !hosts.is_empty() && !hosts.iter().any(|f| f == hid) {
            continue;
        }
        if let Some(t) = h.tools.get(tool) {
            for (i, &n) in t.hours.iter().enumerate() {
                if i < out.len() {
                    out[i] += n;
                }
            }
        }
    }
    out
}

/// Day-of-week distribution (7, Mon..Sun) summed across hosts.
pub fn weekday_series(db: &StatsDb, hosts: &[String], tool: &str) -> Vec<u32> {
    let mut out = vec![0u32; 7];
    for (hid, h) in &db.hosts {
        if !hosts.is_empty() && !hosts.iter().any(|f| f == hid) {
            continue;
        }
        if let Some(t) = h.tools.get(tool) {
            for (i, &n) in t.weekdays.iter().enumerate() {
                if i < out.len() {
                    out[i] += n;
                }
            }
        }
    }
    out
}

/// Combine stats across hosts into a merged ToolStats (for charting/detail).
pub fn merged_tool(db: &StatsDb, hosts: &[String], tool: &str) -> Option<ToolStats> {
    let mut acc = ToolStats::new();
    let mut any = false;
    for (hid, h) in &db.hosts {
        if !hosts.is_empty() && !hosts.iter().any(|f| f == hid) {
            continue;
        }
        let Some(t) = h.tools.get(tool) else { continue };
        any = true;
        for (d, &n) in &t.days {
            *acc.days.entry(d.clone()).or_insert(0) += n;
        }
        for (i, &n) in t.hours.iter().enumerate() {
            if i < acc.hours.len() {
                acc.hours[i] += n;
            }
        }
        for (i, &n) in t.weekdays.iter().enumerate() {
            if i < acc.weekdays.len() {
                acc.weekdays[i] += n;
            }
        }
        acc.raw_count += t.raw_count;
        for (cmd, &n) in &t.raw_cmds {
            *acc.raw_cmds.entry(cmd.clone()).or_insert(0) += n;
        }
        if acc.first_seen.is_none() {
            acc.first_seen = t.first_seen.clone();
        }
        if t.last_used.is_some() {
            acc.last_used = t.last_used.clone();
        }
        if t.last_command.is_some() {
            acc.last_command = t.last_command.clone();
        }
        if let Some(w) = t.watermark {
            if acc.watermark.map(|a| w > a).unwrap_or(true) {
                acc.watermark = Some(w);
            }
        }
    }
    if any {
        Some(acc)
    } else {
        None
    }
}

/// Top-N most used untimestamped commands for a tool.
pub fn top_raw_cmds(stats: &ToolStats, n: usize) -> Vec<(String, u32)> {
    let mut v: Vec<(String, u32)> = stats
        .raw_cmds
        .iter()
        .map(|(k, &v)| (k.clone(), v))
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v.truncate(n);
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::{compute_host_id, matched_tools};
    use std::collections::{HashMap, HashSet};

    fn idx() -> (HashSet<String>, HashMap<String, String>) {
        let names: HashSet<String> = ["git", "rg", "cargo", "ls"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let aliases = HashMap::new();
        (names, aliases)
    }

    fn ev(ts: Option<i64>, cmd: &str, host: &str) -> Event {
        Event::new(ts, "zsh", host, cmd.to_string())
    }

    #[test]
    fn bucket_known_timestamp() {
        // 2025-07-01 10:00 local — construct ts from local time to stay TZ-safe
        let ts = Local
            .with_ymd_and_hms(2025, 7, 1, 10, 0, 0)
            .unwrap()
            .timestamp();
        let (date, hour, weekday) = bucket(ts);
        assert_eq!(date, "2025-07-01");
        assert_eq!(hour, 10);
        // 2025-07-01 is a Tuesday -> weekday index 1 (Mon=0)
        assert_eq!(weekday, 1);
    }

    #[test]
    fn bucket_fallback_for_extremes() {
        let (date, _, _) = bucket(i64::MAX);
        assert!(!date.is_empty());
        let (_, _, _) = bucket(i64::MIN);
    }

    #[test]
    fn apply_counts_timestamped_and_raw() {
        let mut db = StatsDb::new();
        let (names, aliases) = idx();
        let ts = Local
            .with_ymd_and_hms(2025, 7, 1, 9, 0, 0)
            .unwrap()
            .timestamp();
        let events = vec![
            ev(Some(ts), "git status", "h-a"),
            ev(Some(ts + 60), "git log | rg foo", "h-a"),
            ev(None, "ls -la", "h-a"),
            ev(None, "ls -la", "h-a"), // duplicate raw cmd
            ev(Some(ts + 120), "unknown-tool x", "h-a"),
        ];
        let rep = apply_events(&mut db, &events, "h-a", "alpha", &names, &aliases);
        assert_eq!(rep.events, 5);
        assert_eq!(rep.matched, 4); // git x2, rg x1, ls x1
        assert_eq!(rep.skipped, 1); // duplicate raw ls

        let git = &db.hosts["h-a"].tools["git"];
        assert_eq!(git.total(), 2);
        assert_eq!(git.hours[9], 2);
        assert_eq!(git.weekdays[1], 2);
        assert!(git.days.contains_key("2025-07-01"));
        assert!(git.watermark.is_some());
        assert!(git.last_used.is_some());
        assert!(git.first_seen.is_some());

        let ls = &db.hosts["h-a"].tools["ls"];
        assert_eq!(ls.raw_count, 1); // deduped
        assert_eq!(ls.raw_cmds.get("ls -la"), Some(&1));

        let rg = &db.hosts["h-a"].tools["rg"];
        assert_eq!(rg.total(), 1);
    }

    #[test]
    fn watermark_prevents_reingestion() {
        let mut db = StatsDb::new();
        let (names, aliases) = idx();
        let ts = Local
            .with_ymd_and_hms(2025, 7, 1, 9, 0, 0)
            .unwrap()
            .timestamp();
        let batch = vec![
            ev(Some(ts), "git status", "h-a"),
            ev(Some(ts + 10), "git add .", "h-a"),
        ];
        apply_events(&mut db, &batch, "h-a", "alpha", &names, &aliases);
        // re-import the same batch (e.g. full re-read after truncation)
        let rep = apply_events(&mut db, &batch, "h-a", "alpha", &names, &aliases);
        assert_eq!(rep.skipped, 2);
        assert_eq!(rep.matched, 0);
        assert_eq!(db.hosts["h-a"].tools["git"].total(), 2);
        // a newer event still ingests
        let newer = vec![ev(Some(ts + 100), "git push", "h-a")];
        let rep2 = apply_events(&mut db, &newer, "h-a", "alpha", &names, &aliases);
        assert_eq!(rep2.matched, 1);
        assert_eq!(db.hosts["h-a"].tools["git"].total(), 3);
    }

    #[test]
    fn same_second_events_all_count() {
        let mut db = StatsDb::new();
        let (names, aliases) = idx();
        let ts = Local
            .with_ymd_and_hms(2025, 7, 1, 9, 0, 0)
            .unwrap()
            .timestamp();
        let batch = vec![
            ev(Some(ts), "git status", "h-a"),
            ev(Some(ts), "git add .", "h-a"),
        ];
        apply_events(&mut db, &batch, "h-a", "alpha", &names, &aliases);
        assert_eq!(db.hosts["h-a"].tools["git"].total(), 2);
    }

    #[test]
    fn hosts_are_isolated() {
        let mut db = StatsDb::new();
        let (names, aliases) = idx();
        let ts = Local
            .with_ymd_and_hms(2025, 7, 1, 9, 0, 0)
            .unwrap()
            .timestamp();
        apply_events(
            &mut db,
            &[ev(Some(ts), "git status", "h-a")],
            "h-a",
            "alpha",
            &names,
            &aliases,
        );
        apply_events(
            &mut db,
            &[ev(Some(ts), "git status", "h-b")],
            "h-b",
            "beta",
            &names,
            &aliases,
        );
        assert_eq!(db.tool_total(&[], "git"), 2);
        assert_eq!(db.tool_total(&["h-a".to_string()], "git"), 1);
        assert_eq!(db.tool_total(&["h-b".to_string()], "git"), 1);
    }

    #[test]
    fn merge_max_is_idempotent_and_takes_max() {
        let mut a = StatsDb::new();
        let mut b = StatsDb::new();
        let ts = Local
            .with_ymd_and_hms(2025, 7, 1, 9, 0, 0)
            .unwrap()
            .timestamp();
        let (names, aliases) = idx();
        // a already has 2 for the day
        apply_events(
            &mut a,
            &[
                ev(Some(ts), "git status", "h-a"),
                ev(Some(ts + 1), "git status", "h-a"),
            ],
            "h-a",
            "alpha",
            &names,
            &aliases,
        );
        // b has 5 for the same day (aggregate snapshot from another machine)
        apply_events(
            &mut b,
            &[
                ev(Some(ts), "git status", "h-b"),
                ev(Some(ts + 1), "git status", "h-b"),
                ev(Some(ts + 2), "git status", "h-b"),
                ev(Some(ts + 3), "git status", "h-b"),
                ev(Some(ts + 4), "git status", "h-b"),
            ],
            "h-b",
            "beta",
            &names,
            &aliases,
        );
        merge_max(&mut a, &b);
        // h-b's stats copied in
        assert_eq!(a.hosts["h-b"].tools["git"].total(), 5);
        // idempotent
        merge_max(&mut a, &b);
        assert_eq!(a.hosts["h-b"].tools["git"].total(), 5);
        // h-a untouched
        assert_eq!(a.hosts["h-a"].tools["git"].total(), 2);
    }

    #[test]
    fn merge_max_copies_metadata_and_raw() {
        let mut a = StatsDb::new();
        let mut b = StatsDb::new();
        b.tool_mut("h-x", "xbox", "tool").raw_count = 7;
        b.tool_mut("h-x", "xbox", "tool")
            .raw_cmds
            .insert("cmd".into(), 3);
        b.tool_mut("h-x", "xbox", "tool").first_seen = Some("2025-01-01".into());
        b.tool_mut("h-x", "xbox", "tool").last_used = Some("2025-02-01".into());
        b.tool_mut("h-x", "xbox", "tool").watermark = Some(99);
        merge_max(&mut a, &b);
        let t = &a.hosts["h-x"].tools["tool"];
        assert_eq!(t.raw_count, 7);
        assert_eq!(t.raw_cmds.get("cmd"), Some(&3));
        assert_eq!(t.first_seen.as_deref(), Some("2025-01-01"));
        assert_eq!(t.last_used.as_deref(), Some("2025-02-01"));
        assert_eq!(t.watermark, Some(99));
        assert_eq!(a.host_label("h-x"), "xbox");
    }

    #[test]
    fn daily_hour_weekday_series() {
        let mut db = StatsDb::new();
        let (names, aliases) = idx();
        let ts1 = Local
            .with_ymd_and_hms(2025, 7, 1, 9, 0, 0)
            .unwrap()
            .timestamp(); // Tue
        let ts2 = Local
            .with_ymd_and_hms(2025, 7, 1, 21, 0, 0)
            .unwrap()
            .timestamp();
        let ts3 = Local
            .with_ymd_and_hms(2025, 7, 3, 9, 0, 0)
            .unwrap()
            .timestamp(); // Thu
        apply_events(
            &mut db,
            &[
                ev(Some(ts1), "git status", "h-a"),
                ev(Some(ts2), "git status", "h-a"),
            ],
            "h-a",
            "alpha",
            &names,
            &aliases,
        );
        apply_events(
            &mut db,
            &[ev(Some(ts3), "git status", "h-b")],
            "h-b",
            "beta",
            &names,
            &aliases,
        );

        let days = daily_series(&db, &[], "git");
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].0, "2025-07-01");
        assert_eq!(days[0].1, 2);
        assert_eq!(days[1].1, 1);

        let hours = hour_series(&db, &[], "git");
        assert_eq!(hours[9], 2);
        assert_eq!(hours[21], 1);

        let wd = weekday_series(&db, &[], "git");
        assert_eq!(wd[1], 2); // Tue
        assert_eq!(wd[3], 1); // Thu

        // host filter
        let hours_a = hour_series(&db, &["h-a".to_string()], "git");
        assert_eq!(hours_a[9], 1);
        assert_eq!(hours_a[21], 1);
    }

    #[test]
    fn merged_tool_combines_hosts() {
        let mut db = StatsDb::new();
        let (names, aliases) = idx();
        let ts = Local
            .with_ymd_and_hms(2025, 7, 1, 9, 0, 0)
            .unwrap()
            .timestamp();
        apply_events(
            &mut db,
            &[ev(Some(ts), "git status", "h-a")],
            "h-a",
            "alpha",
            &names,
            &aliases,
        );
        apply_events(
            &mut db,
            &[ev(Some(ts), "git status", "h-b")],
            "h-b",
            "beta",
            &names,
            &aliases,
        );
        let m = merged_tool(&db, &[], "git").unwrap();
        assert_eq!(m.total(), 2);
        assert!(merged_tool(&db, &[], "nope").is_none());
        // filtered
        let ma = merged_tool(&db, &["h-a".to_string()], "git").unwrap();
        assert_eq!(ma.total(), 1);
    }

    #[test]
    fn merge_max_guards_short_and_long_buckets() {
        let mut a = StatsDb::new();
        let mut b = StatsDb::new();
        // foreign snapshot with fewer hours buckets than expected
        let mut ts = ToolStats::new();
        ts.hours = vec![1, 2]; // len 2
        b.hosts.insert(
            "h-s".into(),
            crate::store::HostStats {
                hostname: "s".into(),
                tools: [("t".to_string(), ts)].into_iter().collect(),
            },
        );
        merge_max(&mut a, &b);
        let dst = a.hosts["h-s"].tools["t"].clone();
        assert_eq!(dst.hours[0], 1);
        assert_eq!(dst.hours[1], 2);
        assert_eq!(dst.hours[2], 0); // untouched beyond source length
                                     // watermark only advances when strictly greater
        let mut c = StatsDb::new();
        c.tool_mut("h-s", "s", "t").watermark = Some(50);
        merge_max(&mut c, &b); // source has no watermark
        assert_eq!(c.hosts["h-s"].tools["t"].watermark, Some(50));
        // first_seen is only copied when the destination lacks it
        let mut d = StatsDb::new();
        d.tool_mut("h-s", "s", "t").first_seen = Some("2025-01-01".into());
        merge_max(&mut d, &b);
        assert_eq!(
            d.hosts["h-s"].tools["t"].first_seen.as_deref(),
            Some("2025-01-01")
        );
    }

    #[test]
    fn top_raw_cmds_sorted() {
        let mut s = ToolStats::new();
        s.raw_cmds.insert("ls".into(), 5);
        s.raw_cmds.insert("ll".into(), 9);
        s.raw_cmds.insert("la".into(), 1);
        let top = top_raw_cmds(&s, 2);
        assert_eq!(top, vec![("ll".to_string(), 9), ("ls".to_string(), 5)]);
        let all = top_raw_cmds(&s, 10);
        assert_eq!(all.len(), 3);
        assert_eq!(
            top_raw_cmds(&ToolStats::new(), 5),
            Vec::<(String, u32)>::new()
        );
    }

    #[test]
    fn recent_commands_bounded() {
        let mut db = StatsDb::new();
        let (names, aliases) = idx();
        let ts = Local
            .with_ymd_and_hms(2025, 7, 1, 9, 0, 0)
            .unwrap()
            .timestamp();
        let mut events = Vec::new();
        for i in 0..300 {
            events.push(ev(Some(ts + i), "git status", "h-a"));
        }
        let rep = apply_events(&mut db, &events, "h-a", "alpha", &names, &aliases);
        assert_eq!(rep.matched, 300);
        assert_eq!(rep.recent["git"].len(), 200);
    }

    #[test]
    fn matched_via_util_consistency() {
        let names: HashSet<String> = ["git"].iter().map(|s| s.to_string()).collect();
        let aliases: HashMap<String, String> = HashMap::new();
        assert_eq!(
            matched_tools("git log", &names, &aliases),
            vec!["git".to_string()]
        );
        assert_eq!(
            compute_host_id(Some("0123456789abcdef"), "x"),
            "m-0123456789ab"
        );
    }
}
