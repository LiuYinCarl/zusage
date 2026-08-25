//! Background capture agent: installs a lightweight scheduled `zusage capture`
//! so history diffs are pulled continuously even when the TUI is never opened
//! (macOS launchd, Linux systemd user timer, cron fallback).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Interval between captures in seconds (10 minutes).
pub const DEFAULT_INTERVAL_SECS: u64 = 600;

/// Where the agent configuration lives on this machine.
pub fn agent_dir() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        dirs::home_dir().map(|h| h.join("Library").join("LaunchAgents"))
    } else {
        dirs::config_dir().map(|c| c.join("systemd").join("user"))
    }
}

/// The label used for the launchd agent.
pub fn launchd_label() -> &'static str {
    "com.zusage.capture"
}

/// macOS launchd plist that runs `zusage capture` every `interval` seconds.
pub fn launchd_plist(bin: &Path, interval_secs: u64) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin}</string>
        <string>capture</string>
    </array>
    <key>StartInterval</key>
    <integer>{interval}</integer>
    <key>RunAtLoad</key>
    <true/>
    <key>StandardOutPath</key>
    <string>/tmp/zusage-capture.log</string>
    <key>StandardErrorPath</key>
    <string>/tmp/zusage-capture.log</string>
</dict>
</plist>
"#,
        label = launchd_label(),
        bin = bin.display(),
        interval = interval_secs,
    )
}

/// Linux systemd user service unit.
pub fn systemd_service(bin: &Path) -> String {
    format!(
        r#"[Unit]
Description=zusage capture (usage tracking)

[Service]
Type=oneshot
ExecStart={bin} capture

[Install]
WantedBy=default.target
"#,
        bin = bin.display()
    )
}

/// Linux systemd user timer unit (persistent, so missed runs fire on boot).
pub fn systemd_timer(interval_secs: u64) -> String {
    format!(
        r#"[Unit]
Description=zusage capture timer

[Timer]
OnBootSec=1min
OnUnitActiveSec={interval}s
Persistent=true

[Install]
WantedBy=timers.target
"#,
        interval = interval_secs
    )
}

/// Simple cron line fallback (every N minutes).
pub fn cron_line(bin: &Path, interval_secs: u64) -> String {
    let minutes = (interval_secs / 60).max(1);
    format!("*/{minutes} * * * * {bin} capture\n", bin = bin.display())
}

/// The set of files the agent owns, with contents.
pub fn agent_files(bin: &Path, interval_secs: u64) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    if cfg!(target_os = "macos") {
        if let Some(dir) = agent_dir() {
            out.push((
                dir.join(format!("{}.plist", launchd_label())),
                launchd_plist(bin, interval_secs),
            ));
        }
    } else {
        if let Some(dir) = agent_dir() {
            out.push((dir.join("zusage-capture.service"), systemd_service(bin)));
            out.push((
                dir.join("zusage-capture.timer"),
                systemd_timer(interval_secs),
            ));
        }
        if let Some(home) = dirs::home_dir() {
            out.push((home.join(".zusage-cron"), cron_line(bin, interval_secs)));
        }
    }
    out
}

/// Install the agent files. Returns the written paths.
pub fn install_agent(bin: &Path, interval_secs: u64) -> Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    for (path, content) in agent_files(bin, interval_secs) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, content).with_context(|| format!("write {}", path.display()))?;
        written.push(path);
    }
    // Enable the systemd timer when available.
    if !cfg!(target_os = "macos") {
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "enable", "--now", "zusage-capture.timer"])
            .status();
    }
    Ok(written)
}

/// Remove the agent files. Returns the removed paths.
pub fn uninstall_agent() -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    let probe = PathBuf::from("/nonexistent-zusage-probe");
    for (path, _) in agent_files(&probe, DEFAULT_INTERVAL_SECS) {
        if path.exists() {
            fs::remove_file(&path)?;
            removed.push(path);
        }
    }
    if !cfg!(target_os = "macos") {
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "disable", "--now", "zusage-capture.timer"])
            .status();
    }
    Ok(removed)
}

/// Whether the agent appears installed (any owned file exists).
pub fn agent_installed() -> bool {
    let probe = PathBuf::from("/nonexistent-zusage-probe");
    agent_files(&probe, DEFAULT_INTERVAL_SECS)
        .into_iter()
        .any(|(p, _)| p.exists())
}

/// Human-readable agent status.
pub fn agent_status() -> String {
    if agent_installed() {
        "installed".to_string()
    } else {
        "not installed".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launchd_plist_content() {
        let plist = launchd_plist(Path::new("/usr/local/bin/zusage"), 600);
        assert!(plist.contains("<key>Label</key>"));
        assert!(plist.contains("com.zusage.capture"));
        assert!(plist.contains("/usr/local/bin/zusage"));
        assert!(plist.contains("<string>capture</string>"));
        assert!(plist.contains("<integer>600</integer>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(plist.contains("<true/>"));
        // valid XML
        assert!(plist.starts_with("<?xml"));
        assert!(plist.trim_end().ends_with("</plist>"));
    }

    #[test]
    fn systemd_units_content() {
        let svc = systemd_service(Path::new("/usr/bin/zusage"));
        assert!(svc.contains("Type=oneshot"));
        assert!(svc.contains("/usr/bin/zusage capture"));
        let tmr = systemd_timer(600);
        assert!(tmr.contains("Persistent=true"));
        assert!(tmr.contains("OnUnitActiveSec=600s"));
        assert!(tmr.contains("OnBootSec=1min"));
    }

    #[test]
    fn cron_line_format() {
        let line = cron_line(Path::new("/usr/bin/zusage"), 600);
        assert_eq!(line, "*/10 * * * * /usr/bin/zusage capture\n");
        // sub-minute interval clamps to 1 minute
        let line2 = cron_line(Path::new("/x/z"), 30);
        assert!(line2.starts_with("*/1 "));
    }

    #[test]
    fn agent_files_are_consistent() {
        let files = agent_files(Path::new("/bin/zusage"), DEFAULT_INTERVAL_SECS);
        assert!(!files.is_empty());
        for (path, content) in &files {
            assert!(!content.is_empty());
            assert!(path.as_os_str().to_string_lossy().contains("zusage"));
        }
        // stable across calls
        let files2 = agent_files(Path::new("/bin/zusage"), DEFAULT_INTERVAL_SECS);
        assert_eq!(files.len(), files2.len());
    }

    #[test]
    fn install_and_uninstall_real_paths() {
        let _g = crate::testutil::ENV_LOCK.lock().unwrap();
        let t = tempfile::TempDir::new().unwrap();
        let home = t.path().join("home");
        let bin = t.path().join("zusage-bin");
        fs::write(&bin, "#!/bin/sh\n").unwrap();
        // Redirect HOME so agent_dir() lands inside the temp dir.
        let old_home = std::env::var_os("HOME");
        let old_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("HOME", &home);
        std::env::remove_var("XDG_CONFIG_HOME");
        let written = install_agent(&bin, 600).unwrap();
        assert!(!written.is_empty(), "no agent files written");
        for p in &written {
            assert!(p.exists(), "missing {}", p.display());
        }
        assert!(agent_installed());
        assert_eq!(agent_status(), "installed");
        // Re-install is idempotent
        let written2 = install_agent(&bin, 600).unwrap();
        assert_eq!(written.len(), written2.len());
        let removed = uninstall_agent().unwrap();
        assert_eq!(removed.len(), written.len());
        assert!(!agent_installed());
        assert_eq!(agent_status(), "not installed");
        // uninstall again: nothing left to remove
        assert!(uninstall_agent().unwrap().is_empty());
        if let Some(h) = old_home {
            std::env::set_var("HOME", h);
        } else {
            std::env::remove_var("HOME");
        }
        if let Some(x) = old_xdg {
            std::env::set_var("XDG_CONFIG_HOME", x);
        } else {
            std::env::remove_var("XDG_CONFIG_HOME");
        }
    }

    #[test]
    fn agent_dir_respects_home() {
        let _g = crate::testutil::ENV_LOCK.lock().unwrap();
        let t = tempfile::TempDir::new().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", t.path());
        let d = agent_dir().unwrap();
        if cfg!(target_os = "macos") {
            assert!(d.ends_with("Library/LaunchAgents"));
        } else {
            assert!(d.ends_with("systemd/user") || d.ends_with("config"));
        }
        if let Some(h) = old_home {
            std::env::set_var("HOME", h);
        } else {
            std::env::remove_var("HOME");
        }
    }

    #[test]
    fn agent_status_strings() {
        let s = agent_status();
        assert!(s == "installed" || s == "not installed");
    }

    #[test]
    fn install_and_uninstall_roundtrip() {
        // Verify the owned-file set through agent_files alone (no real paths).
        let t = tempfile::TempDir::new().unwrap();
        let fake_bin = t.path().join("zusage");
        fs::write(&fake_bin, "x").unwrap();
        let files = agent_files(&fake_bin, DEFAULT_INTERVAL_SECS);
        assert!(!files.is_empty());
        for (p, c) in &files {
            assert!(!c.is_empty());
            assert!(p.as_os_str().to_string_lossy().contains("zusage"));
        }
    }
}
