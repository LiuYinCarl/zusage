//! Shell history parsers (zsh / bash / fish) and the hook inbox log, plus
//! incremental-capture planning (offset cursors, truncation detection).
//!
//! All parsers are pure: `&str` in, `Vec<(Option<i64>, String)>` out, where the
//! timestamp is `None` when the source format carries no time information.

use std::fs;
use std::io::{Read, Seek};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::store::FileCursor;

// ---------------------------------------------------------------------------
// zsh
// ---------------------------------------------------------------------------

/// Parse zsh history. Supports EXTENDED_HISTORY entries
/// (`: <epoch>:<duration>;<command>`) as well as plain lines (no timestamp).
/// Multi-line commands are stored with `\`+newline continuations and are
/// re-joined here.
pub fn parse_zsh(input: &str) -> Vec<(Option<i64>, String)> {
    let mut out = Vec::new();
    let mut cur_ts: Option<i64> = None;
    let mut cur_cmd = String::new();
    let mut in_entry = false;
    for line in input.lines() {
        if !in_entry {
            match parse_zsh_header(line) {
                Some((ts, cmd)) => {
                    cur_ts = Some(ts);
                    cur_cmd = String::new();
                    in_entry = true;
                    append_continued(&mut cur_cmd, cmd);
                }
                None => {
                    cur_ts = None;
                    cur_cmd = String::new();
                    in_entry = true;
                    append_continued(&mut cur_cmd, line);
                }
            }
        } else {
            append_continued(&mut cur_cmd, line);
        }
        if !line.ends_with('\\') {
            let cmd = finish_cmd(&cur_cmd);
            if !cmd.is_empty() {
                out.push((cur_ts, cmd));
            }
            in_entry = false;
            cur_cmd.clear();
        }
    }
    if in_entry {
        let cmd = finish_cmd(&cur_cmd);
        if !cmd.is_empty() {
            out.push((cur_ts, cmd));
        }
    }
    out
}

/// Trim and strip a trailing continuation backslash from a built command.
fn finish_cmd(cmd: &str) -> String {
    let mut s = cmd.trim_end().to_string();
    if s.ends_with('\\') {
        s.pop();
    }
    s
}

/// Parse a zsh extended-history header line, returning the epoch and command.
/// Returns `None` for plain lines (they may still be commands).
fn parse_zsh_header(line: &str) -> Option<(i64, &str)> {
    let rest = line.strip_prefix(": ")?;
    // `: <ts>:<dur>;<cmd>` — split ts from the remainder at the first ':'.
    if let Some((ts, after)) = rest.split_once(':') {
        let ts: i64 = ts.trim().parse().ok()?;
        // after = "<dur>;<cmd>"
        let (_, cmd) = after.split_once(';')?;
        return Some((ts, cmd));
    }
    // Tolerate `: <ts>;<cmd>` (no duration field).
    if let Some((ts, cmd)) = rest.split_once(';') {
        let ts: i64 = ts.trim().parse().ok()?;
        return Some((ts, cmd));
    }
    None
}

/// Append one physical line to a (possibly multi-line) zsh command.
/// A trailing `\` means the command continues on the next line.
fn append_continued(cmd: &mut String, line: &str) {
    if let Some(rest) = line.strip_suffix('\\') {
        cmd.push_str(rest);
        cmd.push('\n');
    } else {
        cmd.push_str(line);
        cmd.push('\n');
    }
}

// ---------------------------------------------------------------------------
// bash
// ---------------------------------------------------------------------------

/// Parse bash history. With `HISTTIMEFORMAT` set, each command is preceded by a
/// `#<epoch>` line; without it every line is a command with no timestamp.
pub fn parse_bash(input: &str) -> Vec<(Option<i64>, String)> {
    let mut out = Vec::new();
    let mut pending_ts: Option<i64> = None;
    for line in input.lines() {
        if let Some(ts) = parse_hashtag_ts(line) {
            pending_ts = Some(ts);
            continue;
        }
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        out.push((pending_ts.take(), line.to_string()));
    }
    out
}

fn parse_hashtag_ts(line: &str) -> Option<i64> {
    let rest = line.strip_prefix('#')?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

// ---------------------------------------------------------------------------
// fish
// ---------------------------------------------------------------------------

/// Parse fish history (YAML-ish):
/// ```text
/// - cmd: git status
///   when: 1627833600
/// ```
/// Multi-line commands continue on indented lines; `when:` may be absent.
pub fn parse_fish(input: &str) -> Vec<(Option<i64>, String)> {
    let mut out = Vec::new();
    let mut cur: Option<(Option<i64>, String)> = None;
    for line in input.lines() {
        if let Some(rest) = line.strip_prefix("- cmd:") {
            if let Some((ts, cmd)) = cur.take() {
                out.push((ts, cmd.trim_end().to_string()));
            }
            cur = Some((None, format!("{}\n", rest.trim_start())));
        } else if let Some(rest) = line.strip_prefix("  when:") {
            if let Some((ts, _)) = &mut cur {
                *ts = rest.trim().parse().ok();
            }
        } else if line.starts_with("    ") {
            // multi-line command continuation (4-space indent)
            if let Some((_, cmd)) = &mut cur {
                cmd.push_str(line.trim_start());
                cmd.push('\n');
            }
        } else if line.starts_with("  ") {
            let trimmed = line.trim_start();
            // known fields are ignored; other 2-space lines are continuations
            let is_field = trimmed.starts_with("when:")
                || trimmed.starts_with("path:")
                || trimmed.starts_with("pwd:")
                || trimmed.starts_with("status:");
            if !is_field {
                if let Some((_, cmd)) = &mut cur {
                    cmd.push_str(trimmed);
                    cmd.push('\n');
                }
            }
        } else if line.is_empty() {
            // ignore blank separators
        } else {
            // unexpected top-level line: flush current entry, keep the line
            if let Some((ts, cmd)) = cur.take() {
                out.push((ts, cmd.trim_end().to_string()));
            }
            out.push((None, line.trim().to_string()));
        }
    }
    if let Some((ts, cmd)) = cur {
        out.push((ts, cmd.trim_end().to_string()));
    }
    out
}

// ---------------------------------------------------------------------------
// Hook inbox log (usage.log)
// ---------------------------------------------------------------------------

/// Parse the hook inbox: one line per event, `epoch\tcommand`, with multi-line
/// commands continuing on lines that do not start with `digits<TAB>`.
pub fn parse_hook_log(input: &str) -> Vec<(i64, String)> {
    let mut out = Vec::new();
    let mut cur: Option<(i64, String)> = None;
    for line in input.lines() {
        if let Some((ts, cmd)) = parse_hook_line(line) {
            if let Some(c) = cur.take() {
                out.push(c);
            }
            cur = Some((ts, cmd.to_string()));
        } else if let Some((_, cmd)) = &mut cur {
            cmd.push('\n');
            cmd.push_str(line);
        }
    }
    if let Some(c) = cur {
        out.push(c);
    }
    out
}

fn parse_hook_line(line: &str) -> Option<(i64, &str)> {
    let (ts, cmd) = line.split_once('\t')?;
    let ts: i64 = ts.trim().parse().ok()?;
    Some((ts, cmd))
}

// ---------------------------------------------------------------------------
// Incremental capture planning
// ---------------------------------------------------------------------------

/// What to do with a history file on this capture pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// No change; nothing to do.
    Skip,
    /// File grew: read the new bytes from `from`.
    Diff { from: u64 },
    /// New file, truncated, or rewritten with the same size: re-read everything.
    Full,
}

/// Decide the capture plan from the previous cursor and the current file state.
pub fn capture_plan(prev: Option<&FileCursor>, size: u64, mtime_ns: i64) -> Plan {
    match prev {
        None => Plan::Full,
        Some(p) => {
            if size < p.offset {
                Plan::Full // truncated (rotated buffer)
            } else if size > p.offset {
                Plan::Diff { from: p.offset }
            } else if mtime_ns != p.mtime_ns {
                Plan::Full // rewritten with the same size
            } else {
                Plan::Skip
            }
        }
    }
}

/// File metadata helpers.
pub fn file_size(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.len())
}

pub fn mtime_nanos(path: &Path) -> Option<i64> {
    let m = fs::metadata(path).ok()?.modified().ok()?;
    match m.duration_since(UNIX_EPOCH) {
        Ok(d) => Some(d.as_nanos() as i64),
        Err(e) => Some(-(e.duration().as_nanos() as i64)),
    }
}

/// Read `path` from `from`, but only consume bytes up to the last newline so a
/// partially-written trailing line is never parsed. Returns (data, new_offset).
pub fn read_from(path: &Path, from: u64) -> std::io::Result<(Vec<u8>, u64)> {
    let mut f = fs::File::open(path)?;
    f.seek(std::io::SeekFrom::Start(from))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let new_offset = match buf.iter().rposition(|&b| b == b'\n') {
        Some(i) => from + i as u64 + 1,
        None => from, // no complete line yet
    };
    buf.truncate((new_offset - from) as usize);
    Ok((buf, new_offset))
}

/// Re-read the whole file, again stopping at the last complete line.
pub fn read_full(path: &Path) -> std::io::Result<(Vec<u8>, u64)> {
    let mut f = fs::File::open(path)?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let new_offset = match buf.iter().rposition(|&b| b == b'\n') {
        Some(i) => i as u64 + 1,
        None => 0,
    };
    buf.truncate(new_offset as usize);
    Ok((buf, new_offset))
}

/// Convert raw bytes to a UTF-8 string, dropping invalid sequences.
pub fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

// Re-export so tests and capture can use SystemTime without importing.
#[allow(unused)]
pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ------------------------------------------------------------------
    // zsh
    // ------------------------------------------------------------------

    #[test]
    fn zsh_extended_basic() {
        let input = ": 1627833600:2;git status\n: 1627833660:1;cargo build\n";
        let got = parse_zsh(input);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], (Some(1627833600), "git status".to_string()));
        assert_eq!(got[1], (Some(1627833660), "cargo build".to_string()));
    }

    #[test]
    fn zsh_plain_lines_no_timestamp() {
        let input = "ls -la\ncd /tmp\n";
        let got = parse_zsh(input);
        assert_eq!(
            got,
            vec![(None, "ls -la".to_string()), (None, "cd /tmp".to_string())]
        );
    }

    #[test]
    fn zsh_mixed_formats() {
        let input = "plain line\n: 1627833600:2;git status\n: 1627833660:1;cargo build\n";
        let got = parse_zsh(input);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].0, None);
        assert_eq!(got[1].0, Some(1627833600));
    }

    #[test]
    fn zsh_multiline_continuation() {
        // zsh stores multiline commands with `\` + newline
        let input = ": 1627833600:3;echo a\\\necho b\n";
        let got = parse_zsh(input);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0], (Some(1627833600), "echo a\necho b".to_string()));
    }

    #[test]
    fn zsh_multiline_plain() {
        let input = "git commit -m \"first\\\nsecond\"\n";
        let got = parse_zsh(input);
        assert_eq!(got.len(), 1);
        assert_eq!(
            got[0],
            (None, "git commit -m \"first\nsecond\"".to_string())
        );
    }

    #[test]
    fn zsh_trailing_continuation_at_eof_is_emitted() {
        let input = "cd /tmp\n: 100:1;echo x\\\n";
        let got = parse_zsh(input);
        assert_eq!(got.len(), 2);
        assert_eq!(got[1], (Some(100), "echo x".to_string()));
    }

    #[test]
    fn zsh_empty_and_whitespace() {
        assert_eq!(parse_zsh(""), Vec::<(Option<i64>, String)>::new());
        assert_eq!(parse_zsh("\n\n"), Vec::<(Option<i64>, String)>::new());
        // empty commands are skipped entirely
        assert_eq!(parse_zsh(": 1:2;\n"), Vec::<(Option<i64>, String)>::new());
    }

    #[test]
    fn zsh_header_variants() {
        // no duration field
        let input = ": 1627833600;git status\n";
        assert_eq!(
            parse_zsh(input),
            vec![(Some(1627833600), "git status".to_string())]
        );
        // colon inside the command does not confuse the header
        let input = ": 1:2;echo a:b\n";
        assert_eq!(parse_zsh(input), vec![(Some(1), "echo a:b".to_string())]);
        // header with negative/zero duration still parses
        let input = ": 5:0;true\n";
        assert_eq!(parse_zsh(input), vec![(Some(5), "true".to_string())]);
        // "not a header" starts with ": " but is a plain command
        let input = ": foo\n";
        assert_eq!(parse_zsh(input), vec![(None, ": foo".to_string())]);
        // colon followed by junk -> plain line
        let input = ": abc:def;x\n";
        assert_eq!(parse_zsh(input), vec![(None, ": abc:def;x".to_string())]);
    }

    #[test]
    fn zsh_crlf_tolerated() {
        let input = ": 1:2;git status\r\n";
        assert_eq!(parse_zsh(input), vec![(Some(1), "git status".to_string())]);
    }

    #[test]
    fn zsh_negative_ts_not_parsed_as_header() {
        let input = ": -5:2;x\n";
        // "-5" parses as i64, so it IS a header with ts -5
        assert_eq!(parse_zsh(input), vec![(Some(-5), "x".to_string())]);
    }

    // ------------------------------------------------------------------
    // bash
    // ------------------------------------------------------------------

    #[test]
    fn bash_plain_lines() {
        let input = "ls\ncd /tmp\ngit status\n";
        let got = parse_bash(input);
        assert_eq!(got.len(), 3);
        assert!(got.iter().all(|(ts, _)| ts.is_none()));
        assert_eq!(got[2].1, "git status");
    }

    #[test]
    fn bash_with_histtimeformat() {
        let input = "#1627833600\ngit status\n#1627833660\ncargo build\n";
        let got = parse_bash(input);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], (Some(1627833600), "git status".to_string()));
        assert_eq!(got[1], (Some(1627833660), "cargo build".to_string()));
    }

    #[test]
    fn bash_mixed_and_edge_cases() {
        // a command without a preceding timestamp takes pending_ts=None,
        // and a '#' line that is not digits is a command
        let input = "#1627833600\ngit status\n# not a timestamp\nls\n";
        let got = parse_bash(input);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], (Some(1627833600), "git status".to_string()));
        assert_eq!(got[1], (None, "# not a timestamp".to_string()));
        assert_eq!(got[2], (None, "ls".to_string()));
    }

    #[test]
    fn bash_empty_lines_skipped_and_trailing_ts_dropped() {
        let input = "\nls\n\n#1627833600\n";
        let got = parse_bash(input);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0], (None, "ls".to_string()));
    }

    #[test]
    fn bash_command_that_is_hashtag_number_ambiguous() {
        // "#42" as a command (e.g. typed literally) is treated as a timestamp;
        // documented heuristic
        let input = "#42\nls\n";
        let got = parse_bash(input);
        assert_eq!(got[0], (Some(42), "ls".to_string()));
    }

    // ------------------------------------------------------------------
    // fish
    // ------------------------------------------------------------------

    #[test]
    fn fish_basic() {
        let input = "- cmd: git status\n  when: 1627833600\n- cmd: ls -la\n  when: 1627833660\n";
        let got = parse_fish(input);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], (Some(1627833600), "git status".to_string()));
        assert_eq!(got[1], (Some(1627833660), "ls -la".to_string()));
    }

    #[test]
    fn fish_multiline_command() {
        let input = "- cmd: for i in 1 2 3\n    echo $i\n  end\n  when: 1627833600\n";
        let got = parse_fish(input);
        assert_eq!(got.len(), 1);
        assert_eq!(
            got[0],
            (Some(1627833600), "for i in 1 2 3\necho $i\nend".to_string())
        );
    }

    #[test]
    fn fish_continuation_two_space_and_garbage() {
        // 2-space continuation lines that are not fields belong to the command
        let input = "- cmd: first line\n  second line\n  when: 5\n";
        let got = parse_fish(input);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0], (Some(5), "first line\nsecond line".to_string()));
        // 2-space unknown-field-looking lines are treated as continuations
        let input2 = "- cmd: x\n  when: 1\n  path: /tmp\n  pwd: /tmp\n  status: 0\n";
        let got2 = parse_fish(input2);
        assert_eq!(got2.len(), 1);
        assert_eq!(got2[0], (Some(1), "x".to_string()));
        // garbage line mid-file is kept as an entry
        let input3 = "- cmd: a\n  when: 1\nweird line\n- cmd: b\n  when: 2\n";
        let got3 = parse_fish(input3);
        assert_eq!(got3.len(), 3);
        assert_eq!(got3[1], (None, "weird line".to_string()));
    }

    #[test]
    fn fish_without_when_and_unknown_fields() {
        let input =
            "- cmd: old command\n- cmd: git log\n  when: 1627833600\n  path: /tmp\n  pwd: /tmp\n";
        let got = parse_fish(input);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], (None, "old command".to_string()));
        assert_eq!(got[1], (Some(1627833600), "git log".to_string()));
    }

    #[test]
    fn fish_empty_and_garbage() {
        assert_eq!(parse_fish(""), Vec::<(Option<i64>, String)>::new());
        let input = "garbage top-level\n- cmd: ok\n  when: 1\n";
        let got = parse_fish(input);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], (None, "garbage top-level".to_string()));
        assert_eq!(got[1], (Some(1), "ok".to_string()));
    }

    // ------------------------------------------------------------------
    // hook log
    // ------------------------------------------------------------------

    #[test]
    fn hook_log_basic() {
        let input = "1627833600\tgit status\n1627833660\tcargo build\n";
        let got = parse_hook_log(input);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], (1627833600, "git status".to_string()));
        assert_eq!(got[1], (1627833660, "cargo build".to_string()));
    }

    #[test]
    fn hook_log_multiline_command() {
        let input = "1627833600\tgit commit -m \"first\nsecond\"\n1627833660\trg foo\n";
        let got = parse_hook_log(input);
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[0],
            (1627833600, "git commit -m \"first\nsecond\"".to_string())
        );
        assert_eq!(got[1], (1627833660, "rg foo".to_string()));
    }

    #[test]
    fn hook_log_garbage_lines() {
        let input = "not a line\n1627833600\tls\n";
        let got = parse_hook_log(input);
        // garbage attaches to nothing; the valid entry is parsed
        assert_eq!(got.len(), 1);
        assert_eq!(got[0], (1627833600, "ls".to_string()));
    }

    #[test]
    fn hook_log_empty() {
        assert_eq!(parse_hook_log(""), Vec::<(i64, String)>::new());
    }

    // ------------------------------------------------------------------
    // capture planning
    // ------------------------------------------------------------------

    fn cur(size: u64, offset: u64, mtime: i64) -> FileCursor {
        FileCursor {
            size,
            offset,
            mtime_ns: mtime,
        }
    }

    #[test]
    fn plan_no_previous_is_full() {
        assert_eq!(capture_plan(None, 100, 5), Plan::Full);
    }

    #[test]
    fn plan_grew_is_diff() {
        let p = cur(100, 80, 5);
        assert_eq!(capture_plan(Some(&p), 120, 5), Plan::Diff { from: 80 });
    }

    #[test]
    fn plan_unchanged_is_skip() {
        let p = cur(100, 100, 5);
        assert_eq!(capture_plan(Some(&p), 100, 5), Plan::Skip);
    }

    #[test]
    fn plan_truncated_is_full() {
        let p = cur(100, 100, 5);
        assert_eq!(capture_plan(Some(&p), 50, 5), Plan::Full);
        let p2 = cur(100, 80, 5);
        assert_eq!(capture_plan(Some(&p2), 60, 5), Plan::Full);
    }

    #[test]
    fn plan_same_size_different_mtime_is_full() {
        let p = cur(100, 100, 5);
        assert_eq!(capture_plan(Some(&p), 100, 99), Plan::Full);
    }

    #[test]
    fn read_from_returns_complete_lines_only() {
        let t = tempfile::TempDir::new().unwrap();
        let p = t.path().join("h");
        std::fs::write(&p, "line1\nline2\nline3\npartial").unwrap();
        let (data, off) = read_from(&p, 0).unwrap();
        assert_eq!(String::from_utf8_lossy(&data), "line1\nline2\nline3\n");
        assert_eq!(off, 18);
        // from an offset
        let (data2, off2) = read_from(&p, 6).unwrap();
        assert_eq!(String::from_utf8_lossy(&data2), "line2\nline3\n");
        assert_eq!(off2, 18);
        // no newline at all -> nothing consumed
        let p2 = t.path().join("h2");
        std::fs::write(&p2, "partial").unwrap();
        let (data3, off3) = read_from(&p2, 0).unwrap();
        assert!(data3.is_empty());
        assert_eq!(off3, 0);
    }

    #[test]
    fn read_full_stops_at_last_newline() {
        let t = tempfile::TempDir::new().unwrap();
        let p = t.path().join("h");
        std::fs::write(&p, "a\nb\npartial").unwrap();
        let (data, off) = read_full(&p).unwrap();
        assert_eq!(String::from_utf8_lossy(&data), "a\nb\n");
        assert_eq!(off, 4);
    }

    #[test]
    fn mtime_and_size_helpers() {
        let t = tempfile::TempDir::new().unwrap();
        let p = t.path().join("h");
        std::fs::write(&p, "abc").unwrap();
        assert_eq!(file_size(&p), Some(3));
        assert!(mtime_nanos(&p).is_some());
        assert_eq!(file_size(&t.path().join("nope")), None);
        assert_eq!(mtime_nanos(&t.path().join("nope")), None);
    }

    #[test]
    fn lossy_converts_bytes() {
        assert_eq!(lossy(b"hello"), "hello");
        assert_eq!(lossy(b"\xff\xfe"), "\u{fffd}\u{fffd}");
    }
}
