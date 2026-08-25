//! Low-level helpers: command-line tokenization, tool matching and host ids.
//!
//! All functions here are pure (no I/O) so they are exhaustively unit tested.

use std::collections::{HashMap, HashSet};

/// Runner prefixes that name a wrapper, not the actual tool.
const RUNNERS: &[&str] = &[
    "sudo", "doas", "env", "time", "command", "nohup", "nice", "noglob", "builtin", "exec",
];

/// Flags that consume a following value (used to skip `-u root` style pairs).
const VALUE_FLAGS: &[&str] = &["-u", "-g", "-n"];

/// Split a command line into segments on pipeline / compound operators.
///
/// Splits on `|`, `;` and `&` (covering `|`, `&&`, `&`, `;`, `2>&1` is a no-op
/// because leftover fragments simply never match any tool). Empty segments are
/// dropped. This lets `git log | rg foo` count both `git` and `rg`.
pub fn command_segments(line: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    let mut start = 0usize;
    for (i, b) in line.bytes().enumerate() {
        if b == b'|' || b == b';' || b == b'&' {
            let seg = line[start..i].trim();
            if !seg.is_empty() {
                out.push(seg);
            }
            start = i + 1;
        }
    }
    let last = line[start..].trim();
    if !last.is_empty() {
        out.push(last);
    }
    out
}

/// Extract candidate command words from one segment, skipping runner prefixes,
/// flags and `env`-style assignments. The first returned word is the tool.
pub fn command_words(segment: &str) -> Vec<&str> {
    let toks: Vec<&str> = segment.split_whitespace().collect();
    let mut out: Vec<&str> = Vec::new();
    let mut i = 0usize;
    let mut skip_value = false; // previous flag consumed a following value
    while i < toks.len() {
        let mut t = toks[i];
        // Strip any number of leading backslashes (alias escape).
        while let Some(stripped) = t.strip_prefix('\\') {
            t = stripped;
        }
        if skip_value {
            skip_value = false;
            i += 1;
            continue;
        }
        if out.is_empty() && is_assignment(t) {
            // `FOO=1 cmd` — inline env assignment before the tool.
            i += 1;
            continue;
        }
        if out.is_empty() && RUNNERS.contains(&t) {
            i += 1;
            if t == "env" {
                // `env FOO=1 BAR=2 cmd`, `env -i cmd` — skip assignments and flags.
                while i < toks.len() && (is_assignment(toks[i]) || toks[i].starts_with('-')) {
                    i += 1;
                }
            }
            continue;
        }
        if t.starts_with('-') {
            skip_value = VALUE_FLAGS.contains(&t);
            i += 1;
            continue;
        }
        out.push(t);
        i += 1;
    }
    out
}

fn is_assignment(tok: &str) -> bool {
    match tok.find('=') {
        Some(eq) => eq > 0 && !tok[..eq].contains(char::is_whitespace),
        None => false,
    }
}

/// Reduce a word to a plain tool name: drop any path prefix and alias-escape `\`.
pub fn tool_name_from_word(word: &str) -> &str {
    let mut w = word.rsplit('/').next().unwrap_or(word);
    while let Some(stripped) = w.strip_prefix('\\') {
        w = stripped;
    }
    w
}

/// Match a full command line against the known tool set.
///
/// Returns deduplicated tool names, resolving `aliases` (alias -> target) and
/// counting every pipeline segment. Real tool names live in `names`; alias
/// names must not be in `names` (their counts are attributed to the target).
pub fn matched_tools<S>(line: &str, names: &HashSet<S>, aliases: &HashMap<S, S>) -> Vec<String>
where
    S: std::borrow::Borrow<str> + Eq + std::hash::Hash,
{
    let mut found: Vec<String> = Vec::new();
    for seg in command_segments(line) {
        let words = command_words(seg);
        let Some(w) = words.first() else { continue };
        let name = tool_name_from_word(w);
        let target = match aliases.get(name) {
            Some(t) => Some(t.borrow().to_string()),
            None => names.contains(name).then(|| name.to_string()),
        };
        if let Some(t) = target {
            if !found.iter().any(|f| f == &t) {
                found.push(t);
            }
        }
    }
    found
}

/// Stable host id from a machine id (preferred) or hostname (fallback).
///
/// The id is meant to travel with captured events so logs can be copied
/// between machines and aggregated per host.
pub fn compute_host_id(machine_id: Option<&str>, hostname: &str) -> String {
    if let Some(m) = machine_id {
        let m = m.trim();
        if !m.is_empty() {
            let take = m.len().min(12);
            return format!("m-{}", &m[..take]);
        }
    }
    let h = hostname.trim();
    if h.is_empty() {
        "unknown".to_string()
    } else {
        format!("h-{}", h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names<'a>(list: &[&'a str]) -> HashSet<&'a str> {
        list.iter().copied().collect()
    }

    #[test]
    fn segments_splits_pipelines_and_compounds() {
        assert_eq!(
            command_segments("git log | rg foo"),
            vec!["git log", "rg foo"]
        );
        assert_eq!(
            command_segments("cd foo && cargo build"),
            vec!["cd foo", "cargo build"]
        );
        assert_eq!(command_segments("a;b"), vec!["a", "b"]);
        assert_eq!(
            command_segments("one | two; three && four"),
            vec!["one", "two", "three", "four"]
        );
        // empty / edge cases
        assert_eq!(command_segments(""), Vec::<&str>::new());
        assert_eq!(command_segments("   "), Vec::<&str>::new());
        assert_eq!(command_segments("|"), Vec::<&str>::new());
        assert_eq!(command_segments("echo x |"), vec!["echo x"]);
        assert_eq!(command_segments("| echo x"), vec!["echo x"]);
        // `2>&1` creates a junk fragment that simply matches nothing
        assert_eq!(
            command_segments("git log 2>&1 | rg x"),
            vec!["git log 2>", "1", "rg x"]
        );
        // embedded separators inside quoted args still split (documented heuristic)
        assert_eq!(
            command_segments(r#"echo "a;b""#),
            vec![r#"echo "a"#.trim(), r#"b""#]
        );
    }

    #[test]
    fn words_plain() {
        assert_eq!(command_words("git status"), vec!["git", "status"]);
        assert_eq!(command_words("rg foo -n"), vec!["rg", "foo"]);
        assert_eq!(command_words("  cargo  build  "), vec!["cargo", "build"]);
    }

    #[test]
    fn words_skips_runners() {
        assert_eq!(command_words("sudo cargo build"), vec!["cargo", "build"]);
        assert_eq!(
            command_words("sudo -u root cargo build"),
            vec!["cargo", "build"]
        );
        assert_eq!(command_words("sudo -i"), Vec::<&str>::new());
        assert_eq!(command_words("doas ls"), vec!["ls"]);
        assert_eq!(command_words("time cargo build"), vec!["cargo", "build"]);
        assert_eq!(command_words("command -v rg"), vec!["rg"]); // `command` skipped, -v skipped
        assert_eq!(command_words("nohup rsync -av ./x"), vec!["rsync", "./x"]);
        assert_eq!(command_words("nice -n 5 make"), vec!["make"]);
        assert_eq!(command_words("noglob rg 'a b'"), vec!["rg", "'a", "b'"]);
        assert_eq!(command_words("builtin cd /tmp"), vec!["cd", "/tmp"]);
        assert_eq!(command_words("exec zsh"), vec!["zsh"]);
    }

    #[test]
    fn words_env_assignments() {
        assert_eq!(
            command_words("env FOO=1 BAR=2 cargo build"),
            vec!["cargo", "build"]
        );
        assert_eq!(command_words("env -i PATH=/x ls"), vec!["ls"]);
        // inline assignment before the tool is skipped too
        assert_eq!(command_words("FOO=1 cargo build"), vec!["cargo", "build"]);
    }

    #[test]
    fn words_skips_flags() {
        assert_eq!(command_words("ls -la"), vec!["ls"]); // flags after the tool are dropped
        assert_eq!(command_words("rustup -v"), vec!["rustup"]); // tool kept, flag dropped
                                                                // flag with value (sudo -u, nice -n)
        assert_eq!(command_words("sudo -u root whoami"), vec!["whoami"]);
        assert_eq!(command_words("nice -n 5 cmd"), vec!["cmd"]);
        assert_eq!(command_words("sudo -g group cmd"), vec!["cmd"]);
        // flag with value then flag without
        assert_eq!(command_words("sudo -u root -E cmd"), vec!["cmd"]);
    }

    #[test]
    fn words_backslash_alias_escape() {
        assert_eq!(command_words(r"\rg foo"), vec!["rg", "foo"]);
        assert_eq!(command_words(r"\\rg foo"), vec!["rg", "foo"]); // double backslash: first stripped
    }

    #[test]
    fn words_empty_and_edges() {
        assert_eq!(command_words(""), Vec::<&str>::new());
        assert_eq!(command_words("   "), Vec::<&str>::new());
        assert_eq!(command_words("-"), Vec::<&str>::new());
        assert_eq!(command_words("git"), vec!["git"]);
        // unicode survives
        assert_eq!(
            command_words("echo 你好 世界"),
            vec!["echo", "你好", "世界"]
        );
    }

    #[test]
    fn tool_name_strips_path() {
        assert_eq!(tool_name_from_word("git"), "git");
        assert_eq!(tool_name_from_word("/usr/local/bin/rg"), "rg");
        assert_eq!(tool_name_from_word("/opt/homebrew/bin/cargo"), "cargo");
        assert_eq!(tool_name_from_word(r"\rg"), "rg");
        assert_eq!(tool_name_from_word(r"/x/\\ls"), "ls");
        assert_eq!(tool_name_from_word(""), "");
    }

    #[test]
    fn matching_basic_and_pipeline() {
        let n = names(&["git", "rg", "cargo", "ls"]);
        let a: HashMap<&str, &str> = HashMap::new();
        assert_eq!(matched_tools("git status", &n, &a), vec!["git"]);
        assert_eq!(matched_tools("git log | rg foo", &n, &a), vec!["git", "rg"]);
        assert_eq!(matched_tools("rg a | rg b", &n, &a), vec!["rg"]);
        assert_eq!(
            matched_tools("ls -la; git add .", &n, &a),
            vec!["ls", "git"]
        );
        assert_eq!(
            matched_tools("cd /tmp && cargo build", &n, &a),
            vec!["cargo"]
        );
        // unknown tools are ignored
        assert_eq!(matched_tools("emacs foo", &n, &a), Vec::<String>::new());
        // sudo runner
        assert_eq!(matched_tools("sudo git push", &n, &a), vec!["git"]);
        // full path invocation
        assert_eq!(
            matched_tools("/opt/homebrew/bin/rg foo", &n, &a),
            vec!["rg"]
        );
        // escaped alias form still matches the real binary
        assert_eq!(matched_tools(r"\rg foo", &n, &a), vec!["rg"]);
    }

    #[test]
    fn matching_aliases_resolve_to_target() {
        let n = names(&["ls", "rg"]);
        let a: HashMap<&str, &str> = [("ll", "ls"), ("rgr", "rg")].into_iter().collect();
        assert_eq!(matched_tools("ll -la", &n, &a), vec!["ls"]);
        assert_eq!(matched_tools("rgr x", &n, &a), vec!["rg"]);
        // alias and real usage both counted once
        assert_eq!(matched_tools("ls -la; ll -a", &n, &a), vec!["ls"]);
        // alias names themselves are not matched directly
        assert_eq!(matched_tools("ll", &names(&["ll"]), &a), vec!["ls"]);
    }

    #[test]
    fn matching_no_tools_registered() {
        let n: HashSet<&str> = HashSet::new();
        let a: HashMap<&str, &str> = HashMap::new();
        assert_eq!(matched_tools("git status", &n, &a), Vec::<String>::new());
    }

    #[test]
    fn host_id_prefers_machine_id() {
        assert_eq!(
            compute_host_id(Some("0123456789abcdef0123456789abcdef"), "mac"),
            "m-0123456789ab"
        );
        assert_eq!(compute_host_id(Some("   "), "mac"), "h-mac");
        assert_eq!(compute_host_id(Some(""), "mac"), "h-mac");
        assert_eq!(compute_host_id(Some("abc"), "mac"), "m-abc");
    }

    #[test]
    fn host_id_falls_back_to_hostname() {
        assert_eq!(compute_host_id(None, "work-mac"), "h-work-mac");
        assert_eq!(compute_host_id(None, "  spaced  "), "h-spaced");
        assert_eq!(compute_host_id(None, ""), "unknown");
    }

    #[test]
    fn assignments_are_recognized() {
        assert!(is_assignment("FOO=1"));
        assert!(is_assignment("FOO="));
        assert!(is_assignment("A_B_C=1"));
        assert!(!is_assignment("=x"));
        assert!(!is_assignment("cmd"));
        assert!(is_assignment("cmd=")); // empty value is still an assignment
    }
}
