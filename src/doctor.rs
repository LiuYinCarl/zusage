//! Doctor: inspect the shell history configuration and data-source status,
//! report actionable findings, and optionally apply the suggested fixes.

use std::fs;
use std::path::Path;

use anyhow::Result;

/// Severity of a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Err,
}

impl Level {
    pub fn symbol(self) -> &'static str {
        match self {
            Level::Ok => "[✓]",
            Level::Warn => "[!]",
            Level::Err => "[✗]",
        }
    }
}

/// One health finding.
#[derive(Debug, Clone)]
pub struct Finding {
    pub level: Level,
    pub shell: &'static str,
    pub title: String,
    pub detail: String,
    /// Exact lines to add to fix the issue (None when informational).
    pub fix: Option<String>,
}

impl Finding {
    fn ok(shell: &'static str, title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            level: Level::Ok,
            shell,
            title: title.into(),
            detail: detail.into(),
            fix: None,
        }
    }
    fn warn(
        shell: &'static str,
        title: impl Into<String>,
        detail: impl Into<String>,
        fix: Option<String>,
    ) -> Self {
        Self {
            level: Level::Warn,
            shell,
            title: title.into(),
            detail: detail.into(),
            fix,
        }
    }
    fn err(
        shell: &'static str,
        title: impl Into<String>,
        detail: impl Into<String>,
        fix: Option<String>,
    ) -> Self {
        Self {
            level: Level::Err,
            shell,
            title: title.into(),
            detail: detail.into(),
            fix,
        }
    }
}

/// Check a zsh config file content for recommended settings.
pub fn check_zsh(cfg: &str, has_timestamps: bool) -> Vec<Finding> {
    let mut out = Vec::new();
    let has = |opt: &str| {
        cfg.lines().any(|l| {
            let l = l.trim_start();
            l.starts_with("setopt") && l.split_whitespace().any(|w| w == opt)
        })
    };
    let get_num = |name: &str| -> Option<u64> {
        cfg.lines().find_map(|l| {
            let l = l.trim();
            let (_, rest) = l.split_once(name)?;
            let rest = rest.trim();
            if let Some(v) = rest.strip_prefix('=').or_else(|| rest.strip_prefix(' ')) {
                v.trim().parse().ok()
            } else {
                None
            }
        })
    };

    if has("EXTENDED_HISTORY") {
        out.push(Finding::ok(
            "zsh",
            "EXTENDED_HISTORY enabled",
            "history carries timestamps",
        ));
    } else {
        out.push(Finding::err(
            "zsh",
            "EXTENDED_HISTORY not enabled",
            "commands are stored without timestamps, so time distributions cannot be computed from history",
            Some("setopt EXTENDED_HISTORY".into()),
        ));
    }
    if has("INC_APPEND_HISTORY") || has("SHARE_HISTORY") {
        out.push(Finding::ok(
            "zsh",
            "history is written incrementally",
            "commands survive crashes and multiple terminals",
        ));
    } else {
        out.push(Finding::warn(
            "zsh",
            "history only saved on shell exit",
            "commands may be lost on crash; add INC_APPEND_HISTORY",
            Some("setopt INC_APPEND_HISTORY".into()),
        ));
    }
    for dup in [
        "HIST_IGNORE_ALL_DUPS",
        "HIST_SAVE_NO_DUPS",
        "HIST_IGNORE_DUPS",
    ] {
        if has(dup) {
            out.push(Finding::warn(
                "zsh",
                format!("{dup} enabled"),
                "repeated commands are stored once, so usage counts are underestimated (install the hook for accurate counts)",
                Some(format!("# unsetopt {dup}   # or: zusage hook install")),
            ));
        }
    }
    let savehist = get_num("SAVEHIST").or_else(|| get_num("HISTSIZE"));
    match savehist {
        Some(n) if n >= 10000 => {
            out.push(Finding::ok(
                "zsh",
                format!("history capacity {n}"),
                "large enough to avoid fast rotation",
            ));
        }
        Some(n) => {
            out.push(Finding::warn(
                "zsh",
                format!("history capacity only {n}"),
                "small capacity rotates the history quickly; consider raising SAVEHIST",
                Some("export SAVEHIST=100000".into()),
            ));
        }
        None => {
            out.push(Finding::warn(
                "zsh",
                "SAVEHIST not set",
                "defaults are small (100); old entries vanish quickly",
                Some("export SAVEHIST=100000".into()),
            ));
        }
    }
    if !has_timestamps && !has("EXTENDED_HISTORY") {
        out.push(Finding::warn(
            "zsh",
            "history file has no timestamps",
            "install the hook for precise real-time tracking",
            Some("zusage hook install".into()),
        ));
    }
    out
}

/// Check a bash config file content for recommended settings.
pub fn check_bash(cfg: &str, has_timestamps: bool) -> Vec<Finding> {
    let mut out = Vec::new();
    if cfg.contains("HISTTIMEFORMAT") {
        out.push(Finding::ok(
            "bash",
            "HISTTIMEFORMAT set",
            "history carries timestamps",
        ));
    } else {
        out.push(Finding::err(
            "bash",
            "HISTTIMEFORMAT not set",
            "commands are stored without timestamps; time distributions unavailable",
            Some("export HISTTIMEFORMAT='%F %T '".into()),
        ));
    }
    if cfg.contains("histappend") {
        out.push(Finding::ok(
            "bash",
            "histappend enabled",
            "history appends instead of overwriting",
        ));
    } else {
        out.push(Finding::warn(
            "bash",
            "histappend not enabled",
            "history is overwritten on exit, losing entries from other sessions",
            Some("shopt -s histappend\nPROMPT_COMMAND=\"history -a;$PROMPT_COMMAND\"".into()),
        ));
    }
    let has_size = |name: &str| -> Option<u64> {
        cfg.lines().find_map(|l| {
            let l = l.trim();
            let (_, rest) = l.split_once(name)?;
            let rest = rest.trim();
            let rest = rest.strip_prefix('=').or_else(|| rest.strip_prefix(' '))?;
            rest.trim().parse().ok()
        })
    };
    let sizes = has_size("HISTSIZE").or(has_size("HISTFILESIZE"));
    match sizes {
        Some(n) if n >= 10000 => out.push(Finding::ok(
            "bash",
            format!("history capacity {n}"),
            "large enough",
        )),
        Some(n) => {
            out.push(Finding::warn(
                "bash",
                format!("history capacity only {n}"),
                "small capacity rotates history quickly",
                Some("export HISTSIZE=100000\nexport HISTFILESIZE=100000".into()),
            ));
        }
        None => {
            out.push(Finding::warn(
                "bash",
                "HISTSIZE/HISTFILESIZE not set",
                "defaults (500) rotate history quickly",
                Some("export HISTSIZE=100000\nexport HISTFILESIZE=100000".into()),
            ));
        }
    }
    if !has_timestamps && !cfg.contains("HISTTIMEFORMAT") {
        out.push(Finding::warn(
            "bash",
            "history file has no timestamps",
            "install the hook for precise tracking",
            Some("zusage hook install".into()),
        ));
    }
    out
}

/// Check fish (timestamps are stored by default; just note history existence).
pub fn check_fish(has_history: bool, has_hook: bool) -> Vec<Finding> {
    let mut out = Vec::new();
    if has_history {
        out.push(Finding::ok(
            "fish",
            "history file present",
            "fish stores timestamps by default",
        ));
    } else {
        out.push(Finding::warn(
            "fish",
            "no fish history found",
            "nothing to track yet",
            None,
        ));
    }
    if has_hook {
        out.push(Finding::ok(
            "fish",
            "hook installed",
            "real-time capture active",
        ));
    }
    out
}

/// Data-source status findings (shared across shells).
pub fn check_data_sources(
    has_hook: bool,
    has_agent: bool,
    ts_coverage: f64,
    last_capture: Option<i64>,
    now: i64,
) -> Vec<Finding> {
    let mut out = Vec::new();
    if has_hook {
        out.push(Finding::ok(
            "data",
            "hook installed",
            "real-time per-command capture active",
        ));
    } else {
        out.push(Finding::warn(
            "data",
            "hook not installed",
            "rely on history parsing; timestamps may be missing",
            Some("zusage hook install".into()),
        ));
    }
    if has_agent {
        out.push(Finding::ok(
            "data",
            "capture agent installed",
            "history diffs are pulled continuously",
        ));
    } else {
        out.push(Finding::warn(
            "data",
            "capture agent not installed",
            "data is only captured when zusage runs; long gaps may lose history",
            Some("zusage agent install".into()),
        ));
    }
    if let Some(lc) = last_capture {
        let age_h = (now - lc) as f64 / 3600.0;
        if age_h < 24.0 {
            out.push(Finding::ok(
                "data",
                format!("last capture {age_h:.1}h ago"),
                "fresh",
            ));
        } else {
            out.push(Finding::warn(
                "data",
                format!("last capture {age_h:.1}h ago"),
                "stale; run `zusage capture` or install the agent",
                None,
            ));
        }
    }
    if ts_coverage < 0.5 {
        out.push(Finding::warn(
            "data",
            "low timestamp coverage",
            "most captured events lack timestamps; time charts will be empty",
            Some("zusage hook install".into()),
        ));
    }
    out
}

/// Read the rc files that exist for the given home directory.
pub fn read_rc_files(home: &Path) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    for f in ["zshrc", "zprofile", "zshenv"] {
        let p = home.join(format!(".{f}"));
        if let Ok(s) = fs::read_to_string(&p) {
            out.push(("zsh", s));
            break;
        }
    }
    for f in ["bashrc", "bash_profile", "profile"] {
        let p = home.join(format!(".{f}"));
        if let Ok(s) = fs::read_to_string(&p) {
            out.push(("bash", s));
            break;
        }
    }
    out
}

/// Detect whether a history file contains timestamped entries (heuristic).
pub fn history_has_timestamps(kind: &str, content: &str) -> bool {
    match kind {
        "zsh" => content.lines().any(|l| {
            l.starts_with(": ")
                && l[2..]
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false)
        }),
        "bash" => content.lines().any(|l| {
            l.starts_with('#') && l[1..].bytes().all(|b| b.is_ascii_digit()) && l.len() > 1
        }),
        "fish" => content.contains("when:"),
        _ => false,
    }
}

/// Markers delimiting the doctor-managed block in rc files (same `#####`
/// style as the hook block, so all zusage-written content is easy to spot).
pub const DOCTOR_MARKER: &str = "##### zusage doctor (managed by zusage) #####";
pub const DOCTOR_MARKER_END: &str = "##### end zusage doctor #####";

/// Apply fixes as one managed block in the rc file: the whole set is written
/// between `#####` marker lines (replacing an existing doctor block, or
/// appending one). Returns the number of fix lines written.
pub fn apply_block(rc: &Path, lines: &str) -> Result<()> {
    if let Some(parent) = rc.parent() {
        fs::create_dir_all(parent)?;
    }
    let existing = fs::read_to_string(rc).unwrap_or_default();
    let body = format!("{lines}\n");
    let block = format!("{DOCTOR_MARKER}\n{body}{DOCTOR_MARKER_END}\n");
    let updated = crate::hook::replace_block(&existing, DOCTOR_MARKER, DOCTOR_MARKER_END, &block);
    if updated != existing {
        fs::write(rc, updated)?;
    }
    Ok(())
}

/// Human-readable report of findings.
pub fn format_report(findings: &[Finding]) -> String {
    let mut out = String::new();
    for f in findings {
        out.push_str(&format!("{} [{}] {}\n", f.level.symbol(), f.shell, f.title));
        out.push_str(&format!("      {}\n", f.detail));
    }
    out
}

/// Whether any finding requires attention (Err level).
pub fn needs_attention(findings: &[Finding]) -> bool {
    findings.iter().any(|f| f.level == Level::Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zsh_good_config() {
        let cfg = "setopt EXTENDED_HISTORY\nsetopt INC_APPEND_HISTORY\nexport SAVEHIST=100000\nexport HISTSIZE=100000\n";
        let findings = check_zsh(cfg, true);
        assert!(
            findings.iter().all(|f| f.level == Level::Ok),
            "{findings:?}"
        );
    }

    #[test]
    fn zsh_missing_extended_history() {
        let cfg = "export SAVEHIST=100000\n";
        let findings = check_zsh(cfg, false);
        let ext = findings
            .iter()
            .find(|f| f.title.starts_with("EXTENDED_HISTORY not"))
            .unwrap();
        assert_eq!(ext.level, Level::Err);
        assert_eq!(ext.fix.as_deref(), Some("setopt EXTENDED_HISTORY"));
        // with timestamps present in the file, no duplicate warning
        let findings2 = check_zsh(cfg, true);
        assert!(findings2.iter().all(|f| !f.title.contains("no timestamps")));
    }

    #[test]
    fn zsh_dup_and_small_capacity() {
        let cfg = "setopt HIST_IGNORE_ALL_DUPS\nsetopt EXTENDED_HISTORY\nsetopt INC_APPEND_HISTORY\nexport SAVEHIST=100\n";
        let findings = check_zsh(cfg, true);
        assert!(findings
            .iter()
            .any(|f| f.title.contains("HIST_IGNORE_ALL_DUPS")));
        let cap = findings
            .iter()
            .find(|f| f.title.contains("capacity only 100"))
            .unwrap();
        assert_eq!(cap.level, Level::Warn);
        assert!(cap.fix.as_deref().unwrap().contains("SAVEHIST=100000"));
    }

    #[test]
    fn zsh_no_savehist() {
        let cfg = "setopt EXTENDED_HISTORY\nsetopt INC_APPEND_HISTORY\n";
        let findings = check_zsh(cfg, true);
        assert!(findings.iter().any(|f| f.title == "SAVEHIST not set"));
    }

    #[test]
    fn zsh_unsetopt_forms_not_flagged() {
        let cfg = "unsetopt EXTENDED_HISTORY\n";
        let findings = check_zsh(cfg, false);
        assert!(findings
            .iter()
            .any(|f| f.title.starts_with("EXTENDED_HISTORY not")));
    }

    #[test]
    fn bash_good_config() {
        let cfg = "export HISTTIMEFORMAT='%F %T '\nshopt -s histappend\nexport HISTSIZE=100000\nexport HISTFILESIZE=100000\n";
        let findings = check_bash(cfg, true);
        assert!(
            findings.iter().all(|f| f.level == Level::Ok),
            "{findings:?}"
        );
    }

    #[test]
    fn bash_missing_everything() {
        let findings = check_bash("", false);
        assert!(findings
            .iter()
            .any(|f| f.title.starts_with("HISTTIMEFORMAT not")));
        assert!(findings
            .iter()
            .any(|f| f.title.starts_with("histappend not")));
        assert!(findings
            .iter()
            .any(|f| f.title.starts_with("HISTSIZE/HISTFILESIZE not")));
        let ts = findings
            .iter()
            .find(|f| f.title == "history file has no timestamps")
            .unwrap();
        assert_eq!(ts.fix.as_deref(), Some("zusage hook install"));
    }

    #[test]
    fn bash_small_size_warns() {
        let cfg = "export HISTSIZE=100\n";
        let findings = check_bash(cfg, false);
        assert!(findings
            .iter()
            .any(|f| f.title.contains("capacity only 100")));
    }

    #[test]
    fn fish_checks() {
        let f = check_fish(true, false);
        assert!(f.iter().any(|x| x.title.contains("history file present")));
        let f2 = check_fish(true, true);
        assert!(f2.iter().any(|x| x.title.contains("hook installed")));
        let f3 = check_fish(false, false);
        assert!(f3.iter().any(|x| x.title.contains("no fish history")));
    }

    #[test]
    fn data_sources_status() {
        let now = 1_000_000i64;
        // hook + agent, fresh capture, full coverage -> all ok
        let f = check_data_sources(true, true, 0.9, Some(now - 3600), now);
        assert!(f.iter().all(|x| x.level == Level::Ok), "{f:?}");
        // nothing installed -> warnings with fixes
        let f2 = check_data_sources(false, false, 0.0, None, now);
        assert!(f2.iter().any(|x| x.title.contains("hook not installed")));
        assert!(f2.iter().any(|x| x.title.contains("agent not installed")));
        assert!(f2
            .iter()
            .any(|x| x.title.contains("low timestamp coverage")));
        // stale capture
        let f3 = check_data_sources(true, true, 1.0, Some(now - 48 * 3600), now);
        assert!(f3.iter().any(|x| x.detail.contains("stale")));
    }

    #[test]
    fn read_rc_files_finds_first() {
        let t = tempfile::TempDir::new().unwrap();
        let home = t.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".zprofile"), "setopt EXTENDED_HISTORY\n").unwrap();
        let files = read_rc_files(&home);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "zsh");
        assert!(files[0].1.contains("EXTENDED_HISTORY"));
        // empty home -> no files
        let t2 = tempfile::TempDir::new().unwrap();
        assert!(read_rc_files(t2.path()).is_empty());
    }

    #[test]
    fn history_has_timestamps_heuristics() {
        assert!(history_has_timestamps("zsh", ": 1627833600:2;git status\n"));
        assert!(!history_has_timestamps("zsh", "git status\n"));
        assert!(history_has_timestamps("bash", "#1627833600\ngit status\n"));
        assert!(!history_has_timestamps("bash", "git status\n"));
        assert!(history_has_timestamps("fish", "- cmd: ls\n  when: 1\n"));
        assert!(!history_has_timestamps("fish", "- cmd: ls\n"));
        assert!(!history_has_timestamps("unknown", "x"));
    }

    #[test]
    fn apply_block_writes_between_markers() {
        let t = tempfile::TempDir::new().unwrap();
        let rc = t.path().join(".zshrc");
        std::fs::write(&rc, "setopt SHARE_HISTORY\n").unwrap();
        apply_block(&rc, "setopt EXTENDED_HISTORY\nexport SAVEHIST=100000").unwrap();
        let content = std::fs::read_to_string(&rc).unwrap();
        assert!(content.contains(DOCTOR_MARKER));
        assert!(content.contains(DOCTOR_MARKER_END));
        assert!(content.contains("setopt EXTENDED_HISTORY"));
        assert!(content.contains("export SAVEHIST=100000"));
        assert!(content.starts_with("setopt SHARE_HISTORY"));
        // idempotent: re-applying replaces the same block (single copy)
        apply_block(&rc, "setopt EXTENDED_HISTORY").unwrap();
        let content2 = std::fs::read_to_string(&rc).unwrap();
        assert_eq!(content2.matches(DOCTOR_MARKER).count(), 1);
        assert_eq!(
            content2.matches("setopt EXTENDED_HISTORY").count(),
            1,
            "content2: {content2}"
        );
        // nested dirs are created
        let rc2 = t.path().join("deep/nested/.bashrc");
        apply_block(&rc2, "export Z=3").unwrap();
        assert!(std::fs::read_to_string(&rc2)
            .unwrap()
            .contains(DOCTOR_MARKER));
    }

    #[test]
    fn apply_block_no_trailing_newline_and_empty_rc() {
        let t = tempfile::TempDir::new().unwrap();
        let rc = t.path().join(".zshrc");
        std::fs::write(&rc, "export X=1").unwrap(); // no trailing newline
        apply_block(&rc, "export Y=2").unwrap();
        let content = std::fs::read_to_string(&rc).unwrap();
        assert!(content.contains("export X=1"));
        assert!(content.contains("export Y=2"));
        // empty rc
        let rc2 = t.path().join("empty/.zshrc");
        apply_block(&rc2, "setopt EXTENDED_HISTORY").unwrap();
        let content2 = std::fs::read_to_string(&rc2).unwrap();
        assert!(content2.starts_with(DOCTOR_MARKER));
    }

    #[test]
    fn format_report_and_needs_attention() {
        let f = vec![
            Finding::ok("zsh", "a", "b"),
            Finding::err("zsh", "c", "d", Some("fix".into())),
        ];
        let out = format_report(&f);
        assert!(out.contains("[✓]"));
        assert!(out.contains("[✗]"));
        assert!(needs_attention(&f));
        assert!(!needs_attention(&f[..1]));
    }

    #[test]
    fn level_symbols() {
        assert_eq!(Level::Ok.symbol(), "[✓]");
        assert_eq!(Level::Warn.symbol(), "[!]");
        assert_eq!(Level::Err.symbol(), "[✗]");
    }
}
