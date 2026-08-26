//! Plain-text bar chart and sparkline rendering, shared by the CLI output and
//! the TUI list view (sparkline column).

use std::collections::BTreeMap;

/// Render a horizontal bar chart with labels.
///
/// `data` maps label -> value. Bars are scaled to the widest value; the value
/// is printed after each bar. Empty data renders as "(no data)".
pub fn render_bars(data: &[(String, u32)], width: usize) -> String {
    if data.is_empty() {
        return "  (no data)\n".to_string();
    }
    let max = data.iter().map(|(_, v)| *v).max().unwrap_or(1).max(1);
    let label_w = data
        .iter()
        .map(|(l, _)| l.chars().count())
        .max()
        .unwrap_or(1);
    let value_w = data
        .iter()
        .map(|(_, v)| v.to_string().len())
        .max()
        .unwrap_or(1);
    let bar_w = width.saturating_sub(label_w + value_w + 4).max(3);

    let mut out = String::new();
    for (label, v) in data {
        let filled = if *v == 0 {
            0
        } else {
            ((*v as f64 / max as f64) * bar_w as f64).ceil() as usize
        };
        let filled = filled.min(bar_w);
        out.push_str(&format!("  {:<width$} ", label, width = label_w));
        for i in 0..bar_w {
            out.push(if i < filled { '█' } else { '░' });
        }
        out.push_str(&format!(" {:>width$}\n", v, width = value_w));
    }
    out
}

/// Render one horizontal bar scaled to `max`: filled blocks over a dim base.
/// Used for the TUI distribution tables. Zero values render as the empty base.
pub fn bar(value: u32, max: u32, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let filled = if value == 0 {
        0
    } else {
        ((value as f64 / max.max(1) as f64) * width as f64).ceil() as usize
    };
    let filled = filled.min(width);
    let mut s = String::with_capacity(width);
    for i in 0..width {
        s.push(if i < filled { '█' } else { '░' });
    }
    s
}

/// Render a compact sparkline (used for the per-tool 7-day trend in the TUI).
/// Returns a string of block characters, one per value.
pub fn sparkline(values: &[u32], width: usize) -> String {
    if values.is_empty() || width == 0 {
        return String::new();
    }
    // Downsample to `width` buckets by summing.
    let mut buckets = vec![0u32; width];
    let n = values.len();
    for (i, &v) in values.iter().enumerate() {
        let idx = (i as f64 / n as f64 * width as f64).floor() as usize;
        let idx = idx.min(width - 1);
        buckets[idx] += v;
    }
    let bmax = *buckets.iter().max().unwrap_or(&0).max(&1);
    let chars = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    buckets
        .iter()
        .map(|&b| {
            let level = if b == 0 {
                0
            } else {
                ((b as f64 / bmax as f64) * (chars.len() - 1) as f64).round() as usize
            };
            chars[level.min(chars.len() - 1)]
        })
        .collect()
}

/// Build a daily timeline of `(date, count)` for the last `days` days,
/// filling missing days with zero so charts are contiguous.
pub fn fill_daily_series(
    series: &[(String, u32)],
    days: u32,
    today: chrono::NaiveDate,
) -> Vec<(String, u32)> {
    let mut map: BTreeMap<String, u32> = series.iter().cloned().collect();
    let start = today - chrono::Duration::days(days as i64 - 1);
    let mut out = Vec::new();
    let mut d = start;
    while d <= today {
        let key = d.format("%Y-%m-%d").to_string();
        let v = map.remove(&key).unwrap_or(0);
        out.push((key, v));
        d += chrono::Duration::days(1);
    }
    out
}

/// Abbreviate a date label for chart axes: keep month/day (`07-01`).
pub fn short_date(date: &str) -> String {
    date.chars().skip(5).take(5).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bars_basic() {
        let data = vec![
            ("a".to_string(), 1),
            ("b".to_string(), 3),
            ("c".to_string(), 2),
        ];
        let out = render_bars(&data, 40);
        assert!(out.contains('█'));
        assert!(out.contains("a"));
        assert!(out.contains(" 3"));
        // value printed after each bar
        assert!(out.lines().count() == 3);
    }

    #[test]
    fn bars_scaling_and_zero() {
        let data = vec![
            ("x".to_string(), 10),
            ("y".to_string(), 0),
            ("z".to_string(), 5),
        ];
        let out = render_bars(&data, 40);
        let lines: Vec<&str> = out.lines().collect();
        // zero value renders only empty blocks
        let y = lines[1];
        assert!(y.contains("0"));
        // the max value bar is full
        let x = lines[0];
        assert!(x.contains('█'));
    }

    #[test]
    fn bars_empty_and_single() {
        assert_eq!(render_bars(&[], 40), "  (no data)\n");
        let out = render_bars(&[("only".to_string(), 7)], 20);
        assert!(out.contains('7'));
    }

    #[test]
    fn bars_narrow_width() {
        let data = vec![("longlabel".to_string(), 100)];
        let out = render_bars(&data, 8); // tiny width must not panic
        assert!(out.contains("longlabel"));
    }

    #[test]
    fn bars_unicode_labels() {
        let data = vec![("中文".to_string(), 2)];
        let out = render_bars(&data, 30);
        assert!(out.contains("中文"));
    }

    #[test]
    fn bar_scales_and_pads() {
        assert_eq!(bar(0, 10, 5), "░░░░░");
        assert_eq!(bar(10, 10, 5), "█████");
        assert_eq!(bar(5, 10, 5), "███░░"); // ceil(0.5*5)
        assert_eq!(bar(1, 100, 5), "█░░░░"); // ceil(0.01*5)=1
        assert_eq!(bar(10, 10, 0), "");
        assert_eq!(bar(0, 0, 4), "░░░░"); // max falls back to 1
                                          // value above max clamps
        assert_eq!(bar(20, 10, 4), "████");
    }

    #[test]
    fn sparkline_basic() {
        let s = sparkline(&[1, 2, 3, 4], 4);
        assert_eq!(s.chars().count(), 4);
        // all-zero -> spaces
        assert_eq!(sparkline(&[0, 0, 0], 3), "   ");
        assert_eq!(sparkline(&[], 3), "");
        assert_eq!(sparkline(&[5], 0), "");
    }

    #[test]
    fn sparkline_max_and_downsample() {
        let s = sparkline(&[0, 100, 0, 100], 4);
        assert!(s.chars().any(|c| c == '█'));
        // downsampling: 10 values into 3 buckets
        let s = sparkline(&(0..10).collect::<Vec<u32>>(), 3);
        assert_eq!(s.chars().count(), 3);
    }

    #[test]
    fn fill_daily_series_completes_gaps() {
        let today = chrono::NaiveDate::from_ymd_opt(2025, 7, 5).unwrap();
        let series = vec![("2025-07-01".to_string(), 3), ("2025-07-05".to_string(), 1)];
        let filled = fill_daily_series(&series, 7, today);
        assert_eq!(filled.len(), 7);
        assert_eq!(filled[0].0, "2025-06-29");
        assert_eq!(filled[0].1, 0);
        assert_eq!(filled[2], ("2025-07-01".to_string(), 3));
        assert_eq!(filled[6], ("2025-07-05".to_string(), 1));
    }

    #[test]
    fn fill_daily_series_empty() {
        let today = chrono::NaiveDate::from_ymd_opt(2025, 7, 5).unwrap();
        let filled = fill_daily_series(&[], 3, today);
        assert_eq!(filled.len(), 3);
        assert!(filled.iter().all(|(_, v)| *v == 0));
        assert_eq!(filled[0].0, "2025-07-03");
    }

    #[test]
    fn short_date_abbreviates() {
        assert_eq!(short_date("2025-07-01"), "07-01");
        assert_eq!(short_date(""), "");
        assert_eq!(short_date("2025"), "");
    }
}
